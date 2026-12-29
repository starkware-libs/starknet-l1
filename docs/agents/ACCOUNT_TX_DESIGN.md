# Account transactions: implementation design

This document describes how the node authorizes account actions, queues delayed transfers
and applies policy changes. [WORKING_DESIGN.md](WORKING_DESIGN.md) describes the wider
protocol. Part 5 records the implementation checks.

## Part 1. The model

### Triplet encoding

The node uses `starknet_pq_ledger_core::AccountPolicy`. Each transfer or policy change
selects one row of the corresponding list in the policy in force at execution.
The signed index fixes the guardian requirement, owner count and base delay.

A triplet occupies three bytes in order. The first byte says whether a
guardian must sign (0 or 1). The second is the exact number of distinct
owner keys required, from 0 through 12. Only a guardian can authorize an
action with zero owner signatures. The third byte is the base delay tag.
For example, `00 01 00` requires one owner and no delay, and `01 00 03`
requires the guardian alone and a two-hour delay.

An account has at most twelve logical keys. Each supplies at most one
signature. Every threshold must fit the account's own key count.

| Delay tag | Duration |
|---|---|
| 0 | Immediate |
| 1, 2 | 10, 30 minutes |
| 3, 4 | 2, 6 hours |
| 5, 6, 7 | 1, 2, 4 days |
| 8, 9, 10, 11 | 1, 2, 4, 8 weeks |

Transfers permit tags 0 through 8. Policy changes permit all twelve.
`WatcherAlert` accepts tags 3 through 9 for positive durations and 0 to clear.
Unknown tags fail decoding. All deadlines use exact Unix seconds.

A `TripletIndex` encodes a position from 0 through 5 in one byte.
The account policy determines which positions exist, whether a required
guardian is present and whether there are enough keys.

### Persistent watcher alerts

The configurable policy uses `WatcherAlert`. An idle watcher has no level
or timestamp. Once the sender has watcher authority, a strict increase
takes effect immediately. To lower or clear the level, the block timestamp
must reach the time the current level was set plus its duration, in exact
seconds. The transition rejects an early decrease and any unchanged
level, including a clear while idle.

Every positive change starts a new wait. A clear removes the timestamp.
For example, raising a two-hour alert to six hours at 11:00 allows a
decrease from 17:00. A decrease to two hours at 17:00 permits a clear
from 19:00. Without another transaction the alert stays at two hours.

Disabling the watcher role preserves the alert and its timestamp. The
watcher must re-enable the role before it can lower or clear the alert.
Followers may remove the watcher through a policy change with the usual wait.

After the release phase, transactions execute in block order. An alert
affects subsequent requests in the block. It cannot reverse an earlier
payment or a policy change already in force.

### Watcher history

The node stores a `WatcherState` per watcher address in `watcher_history`.
Each row contains the current alert and a `WatcherHistory` of strict increases.
A policy read uses these histories to resolve a `PendingPolicyChange`.
Disconnect restores the previous row from block undo.

Start with the inclusion timestamp plus the larger of the base delay and
the longest watcher duration at inclusion. A replacement takes a fresh
snapshot. Zero takes effect immediately. For positive waits, merge increases
from the authorizing policy's watchers in chronological order. Include
the request timestamp and stop at the time being evaluated. Ignore any
increase at or after the running deadline. Each earlier increase can extend
the deadline to the request timestamp plus the new duration.

For example, a request at 10:00 is due at 10:30. A raise to two hours at
10:20 pushes it to noon. A second watcher raising to six hours at 11:30
pushes it to 16:00. A raise at 16:00 cannot revive the request. Same-second
raises commute because only the largest eligible extension matters.
A watcher cannot lower a raise until its duration has elapsed, by which
time the extension it imposed on an earlier request has also elapsed.

`pending_deadline` includes eligible raises even before the initial deadline.
It skips histories once two weeks have elapsed since the request or when the
initial wait is zero or at least two weeks.

Every successful Alert prunes raises older than 14 days at the block
timestamp, keeping the exact cutoff. Only a strict increase appends.
A clear keeps recent raises because one may have made another watcher's
extension eligible. If all raises have expired, a nonzero decrease keeps
only the last raise as evidence for the current level, through further
decreases until a clear or a new raise.

The encoding uses a one-byte count followed by up to 175
increases, each an eight-byte little-endian timestamp and a one-byte level.
The history alone takes at most 1,576 bytes. A policy naming six watchers
can require examining up to 1,050 increases.

The stored value starts with a one-byte presence flag for the current
alert. A present alert adds its eight-byte little-endian timestamp and
one-byte level. The history follows, for a maximum of 1,586 bytes in total.
A current level must match the last raise or be lower and set no earlier
than that raise allowed. A watcher with no current alert and no retained
raises has no row.

A run of `k` increases between decreases or clears reaches at least the
`k`th positive level. That level must last at least `2 × k` hours before
a decrease or clear. Completed runs consume disjoint intervals, so at most
168 increases in completed runs fit in 336 hours. The last run adds at
most seven.

### Complete account policy

An account that publishes alerts is a watcher. `AccountPolicy` checks the full proposal.
Encode these fields in order, up to 1,089 bytes. Each list starts with a
one-byte count. Each optional field starts with 0 for absent or 1 followed
by its value.

| Field | Rule |
|---|---|
| Logical keys | 1–12 in increasing order of first slot. No public key and scheme pair may occur twice, even in later slots. |
| Transfer triplets | 1–6 in configured order, each delay at most one week. |
| ChangePolicy triplets | 1–6 in configured order, with any valid delay. |
| Guardian | Optional address. Required if any triplet calls for a guardian. |
| Watchers | Up to six distinct addresses in increasing order. |
| Threshold as guardian | Optional one-byte count from 1 through 6. Absence disables this role. |
| Threshold as watcher | Optional one-byte count. Absence disables this role. |
| Delayed fee cap | 16-byte amount. [Limits the fees](#64-fees) of the account's waiting transfers together. Above zero if a transfer triplet has a delay or the policy names a watcher, whose alert can delay any transfer. |

Every count must fit the account's logical key count. A guardian can use any
six of twelve logical keys. Owners and watchers can use all twelve. Reject identical
triplets in one list. The same triplet can occur in both lists.

Before installing the proposal, check it against the sender, which can
watch itself but cannot be its own guardian.

Only an account with no stored policy row uses the initial policy. It has one
owner-only, zero-delay row for transfers and one for changes, no guardian
and no watchers. It delays no transfer, so it has no fee cap.
It can guard another account with one signature. It cannot issue alerts.
The first stored policy replaces every field, including disabled roles.

### Policy transaction encoding

A `Transaction` encodes a `TxBody` followed by the two signature lists below.

The body starts with version (one byte), flags (one byte), sender (32 bytes),
nonce (eight bytes) and the signed price per gas (16 bytes). All flag bits
are reserved and must be zero. Integers are little-endian.
The next byte selects the action.

| Tag | Action |
|---|---|
| 0 | Transfer triplet index, two-byte `token_id`, one-byte count and up to 16 recipient and amount pairs. |
| 1 | ChangePolicy triplet index, one `stop_actions` byte, then the complete proposed account policy. |
| 2 | Alert level as a delay tag. Zero clears the alert. |

Each index occupies one byte from 0 through 5. A decoded index can still
refer to a missing row. The decoder accepts all known delay tags. Only
0 and 3–9 are valid alert levels.

The `stop_actions` byte is 1 or 0, and no other value decodes. With 1 the
change cancels the sender's waiting transfers and, until the proposed policy
is in force, refuses its new ones. With 0 they wait on, and new ones are taken
under the policy in force ([3.5](#35-outgoing-transfers)). Transfers are the
only actions it stops: policy changes and alerts are taken either way.

One `token_id` applies to the whole transfer, even when the recipient count
is zero. Only 0 (STRK) decodes. Each payment consists of a 32-byte recipient
and a 16-byte amount.

Every body ends with a two-byte metadata length and that many raw bytes.
The decoder accepts only 0 (absent) and 32. Thirty-two zero bytes count as
present and produce a different transaction hash from absent metadata.

Validate the action and network price bounds before checking signatures or
account state. A transfer can name
zero to 16 recipients. Each amount must be positive. The sender cannot
be a recipient. Addresses must be strictly increasing by their 32 bytes, so
each recipient appears once. Wallets combine amounts and sort before signing.
For other actions, check the alert level or validate the proposed policy
against the sender. Checking whether the selected triplet exists needs the active policy.

The caller supplies the chain ID. Hash its ASCII bytes padded on the right with zeros to 32 bytes
followed by the encoded body under `SNPQ/TX/v0`. Both roles sign the
same transaction hash. The block entry commits the ordered public keys for both roles.
Neither signature list contributes to it. The chain ID is absent from the transaction encoding.

A full policy change with metadata has a 1,184-byte body.
The two signature lists carry up to 12 sender and 6 guardian entries.
With a one-byte count per list and up to 17,121 bytes per authorization,
the largest signed transaction is 309,364 bytes. Its hex encoding fits
the default 1 MiB HTTP request limit with the submission envelope.

### Signatures under an account policy

The library checks each role in two stages. `RoleLists<Authorization>`
encodes the sender list followed by the guardian list. Encode each count in one
byte and each entry as the scheme tag, public key and signature. The
scheme fixes the byte lengths. Both counts are mandatory. The sender count is at most
twelve and the guardian count at most six. Two zero counts decode. They cannot authorize any
action because every valid rule requires at least one signature.

Within each list, require strictly increasing pairs of numeric scheme
tag and unsigned public key bytes. Signature bytes never break a tie.
After decoding and checking the body and price, the RPC verifies each supplied
signature against the transaction hash derived with the node's chain ID.
`RoleLists::verify_signatures` checks the sender before the guardian and stops
at the first invalid signature. Positions start at zero in each list.
This check precedes account reads and applies even to retries because the hash
identifies only the body. The node still applies its own admission rules.
For ordinary peer offers and direct node submissions, state checks precede
the node's signature check unless a pending block lists the copy
(`WORKING_DESIGN.md` §4.4).
The signer lists omit signature bytes and preserve both roles and order.

`TxBody::authorize` reads the sender's active policy and looks up
the named guardian only when the selected row requires one. Check the
sender count first, then the guardian count. Return only the first
mismatch. Require exactly the selected row's owner count. A required guardian supplies
exactly its own guardian threshold. Otherwise its list must be empty.
An alert requires just the sender's watcher threshold. A disabled role
cannot sign. Neither role consults a second guardian.

Use each logical key at most once per account and accept only the slot
selected for it. A key shared by the sender and guardian needs an entry
in each list to count for both. An initial account must match the address
derived from its enabled key. These checks return the selected base delay
before any watcher delay applies.

### Replacing a pending policy

`PendingPolicyChange` schedules a complete proposal after authorization.
Look up both triplet indices in the active change list. A pending change
held by a watcher still occupies the slot. A change already in force
does not. The caller resolves that distinction before scheduling.

A shorter base delay can replace immediately. A longer base delay
cannot replace. For equal base delays, the new request must arrive at
least 300 seconds after the pending request, even across different
triplets or roles. Ignore elapsed time and watcher delays when ranking.
A pending change that stops actions is replaced only by one that stops
them too, whatever the delays ([why](#35-outgoing-transfers)).

An accepted replacement starts its full wait and the next spacing
interval from its own inclusion timestamp. Record the greater of its
base delay and the longest active watcher delay at that point.
`initial_deadline` adds that delay to the request timestamp. A refusal
leaves the pending proposal intact.

### Policy storage

The library's `AccountPolicyState` encodes a full policy and an optional
pending change. Until the first policy request, no row is needed, regardless
of the nonce. The first change is immediate.

The account's record holds its cancellation count beside the balance, the nonce
and the waiting fees, as a little-endian `u32`. Each accepted request whose
`stop_actions` is set increments it, even for an identical policy. Such a
request is refused once the count is at its maximum, 2^32 − 1: the count never
returns to a value that a transfer still in the queue was requested under.

A pending change stores a full proposal, the signed change row index, the
request's `stop_actions` as one byte that is 0 or 1,
the request timestamp in Unix seconds and the initial effective delay.
Decode both policies with the same checked policy decoder. The index
refers to the stored policy. A delay above the base requires a watcher
and a valid positive alert level.

A read replays raises from the stored policy's watchers. At the resulting
deadline it returns the proposed policy with no pending change. Only the
next accepted policy request rewrites the row.

### Policy execution

In `starknet-pq-ledger-core`, `prepare_action` checks the verified signer lists against
the sender and any required guardian at the same block position. It returns
the new watcher row or policy row for an accepted alert or policy
request. A pending change whose `stop_actions` is set blocks outgoing
transfers until activation. Under one that keeps transfers they are taken as
the policy in force has them.

A policy may name any watcher address. To issue alerts, the watcher must
enable `threshold_as_watcher` in its own policy.

The library checks the transfer sum even when payment has to wait. The
longer of the signed row's delay and the current watcher levels determines
the wait. A queued request requires a balance for the fee alone, and the
executor checks that the fee fits the [delayed fee cap](#64-fees). It records
the deadline, the sender's cancellation count and the fee. An immediate
payment also requires the principal.

For a due request, `release_decision` checks cancellation first. It then
resolves the policy in force at the block, since a change that kept the
transfer may still wait, and reads that policy's watchers. A higher
alert can postpone payment until the original request time plus the alert
duration. Otherwise the caller can attempt payment from the current balance.
The executor applies these decisions and records the writes for undo.

### Address and initial policy

The initial owner proves control of the key from which the address derives.
Rotating the keys preserves the address. A funded account can pay at nonce zero
or install a full policy immediately. Payments leave the initial policy in force
until the first change, even if the nonce is positive. Later transactions in the
same block see the installed policy.
### Logical keys

One logical key can supply one signature. It contains one or two slots
in the owner's preferred order. Encode the slot count in one byte, then
each scheme tag and its full public key. With the four current schemes
a slot takes 33 bytes. The two SHA2 variants share a hash function and
cannot occur together. The same rule applies to the two BLAKE2s variants.

Select the first slot whose scheme is safe at inclusion, or the first slot
if every scheme is unsafe. For example, a key with slots 4 then 2 uses 4
when both are safe, 2 when only 4 is unsafe, and 4 when both are unsafe.

---

## Part 2. The queue of delayed transfers

### 2.1 The structure

**One ordered table, and one sum per account.**

| Table | Key | Row |
|---|---|---|
| `delayed_transfers` | release time (`u64`, big-endian) ‖ sequence number (`u64`, big-endian): 16 bytes | the transaction's hash (32), the sender (32), the time of the request (8), the sender's **cancel count** at the request (4), the fee the request paid (16), the number of records the request paid to create (1 byte: a transfer has at most `MAX_RECIPIENTS`, 16), and the transfers as the transaction carries them |
| `delayed_meta` | one row | the next sequence number (`u64`) |

A one-recipient transfer is 16 bytes of key and 142 of row. The sender's record in `accounts` holds
`waiting_fees`, the sum of the fees of its rows that are not dead, and its cancel count.

- **Order.** By release time in exact seconds, then by sequence number. The sequence number is a counter of the
  state that starts at 0; a transfer takes its next value each time it is put in the queue, at its request
  and at each reschedule. Transfers that share a release time leave in the order they got it.
- **A transfer enters by its key and leaves at the head.** Nothing reads or removes a row in the middle.
  There is no index from a transaction's hash or from an account to its rows.
- **Cancelling writes nothing to the queue.** An account's record holds a cancel count, a `u32` that
  grows by one each time the account starts a policy change that cancels transfers (3.5). A queue row
  carries the count it was requested under. A block that reads a row whose count is not the account's deletes it; the row is **dead**
  from the cancel until then.
- **Funds are not reserved.** A transfer's amounts stay in the sender's balance until its release, and a
  transfer the sender cannot pay at release is dropped. A cancel returns nothing.
- **A cap on the fees of an account's delayed transfers, not on their number, and no cancel of one
  transfer.** The policy's delayed fee cap limits `waiting_fees` (6.4). Each row is paid for by its
  request, and gas bounds the queue (2.5).
- **It is on disk and nowhere else.** No index in memory, and nothing to rebuild at a restart but one key:
  where the queue starts, which one search finds at open (2.3).
- **Undo** is the rule of item 27 unchanged: a block's undo record holds, for each row it wrote or deleted,
  the row as it was.

### 2.2 The operations

`StateStorage`, the overlay a block executes in (`BlockState`) and both implementations of `Storage` gain
these. `StateStorage` and both storages have the ordered read, as `first_delayed_transfer`, and the read of
the next sequence number; a write reaches a storage as a row of the state. The overlay has the three
operations, as `first_delayed_transfer_at_head`, `push_delayed_transfer` and `delete_delayed_transfer`.

| Operation | Who calls it | What it does |
|---|---|---|
| `push_delayed(release_time, row)` | A transfer that waits (4.1) | Takes the next sequence number, writes the row |
| `first_delayed(from)` | The release phase, a template | The first row at or after the key `from`, with its key; from the lowest key it is the first row of the table. The key lets the release phase step past the rows it read before |
| `delete_delayed(key)` | The release phase | Deletes the row |
| Reschedule | The release phase | `delete_delayed`, then `push_delayed` with the later time |

The ordered read is the one new kind of read. Only the release phase makes it, before any other write of its
block to the queue. It reads the queue at the head, without the rows its own block wrote: it goes on from the
last key it read, so it comes to no row it deleted, and a row it reschedules is due after the block's time,
where it stops. An interval's blocks, which stay in memory until the interval is written, are read as the head.

### 2.3 Complexity

`n` is the number of rows in the queue. A block's release phase examines `k` rows (4.1): it releases or
drops `d` of them and reschedules `s`, with `k = d + s`. A read of the database (RocksDB) searches the sorted
rows in memory and in the files on disk. A write is appended to a log and put in its place among the sorted
rows in memory. The table counts `O(log n)` comparisons for each search or place, not the merging of files,
which comes later.

| Operation | Time | Storage writes |
|---|---|---|
| Insertion | `O(log n)` | 1 row; the counter once a block |
| Release phase of a block that examines `k` rows | `O(k log n)`: a read and a deletion for each row, at the head, and an insertion for each of the `s` reschedules | `k` deletions, next to each other; `s` rows at later keys; for each release, the sender's record and its recipients'; for each drop for funds, the sender's record |
| Reschedule of one, at the head | `O(log n)` | 1 deletion, 1 row |
| Cancel of all an account's transfers | `O(1)` | None on the queue; the account's policy row and its record |
| Memory beside the database's cache; restart | `O(1)` | |
| Undo record of a block of `r` requests that examines `k` rows | `O(r + k)` queue rows: the key of each row written, the whole of each row deleted; and the account records that a release or a drop for funds changes | |

For a live request the release phase reads the sender's policy, the histories
that decide which policy is in force, and that policy's current watcher levels
(4.1, step 4). It checks funds at payment and updates the
sender and recipients. Cancellation skips the watcher reads.

**Where the queue starts.** RocksDB keeps a deleted row in its files, under a marker, until it
merges them, and a search steps over each one it meets. The rows released lately are all at the front, so a
search from the least key would take time in proportion to them, whatever `n` is. The storage therefore keeps
the key of the first row in memory (`RocksDatabase`), and no search starts before it.

- One search finds the key when the database opens. It steps over every deleted row not merged yet: an open
  took 1.3 to 2.3 s in the runs of 2.4, this search included.
- After a write that changes the queue, a search from the earlier of the old key and the first key changed
  finds the new one. So a row written before it, as the undo of a block does, moves it back.
- It is a key and no place in a file, so nothing RocksDB does with its files changes it.

### 2.4 Measurements

The numbers come from benchmark harnesses that are not in this repository. They count the operations on the
queue, with each block's undo record and synced commit. The rest of a release (policy reads, credits) is in
no number.

**Time, on a disk like a cloud volume.** 8 million rows wait, and each block releases about 2,000
and adds 2,000. The process has 2 CPUs and 2 GB of memory, and the disk is limited to 3,000 operations and
140 MiB a second. Mean milliseconds a block over 400 blocks:

| Delays | As implemented | Searching from the least key |
|---|---|---|
| A mix of 10 minutes to a week | 29 | 102 |
| One day for every transfer | 23 | 103 |
| Release times spread evenly, which no policy gives | 27 | 112 |

- The last column grows with the number of rows released lately: it was 252 to 358 ms over blocks 601 to
  800.
- RocksDB merges files beside the blocks, on the same disk. In 800 blocks of the mix run back to back, 158 ran
  during a merge and took 43 ms on average, the slowest 585 ms. 43 ran during a flush alone and took 26 ms, the
  slowest 136 ms. The other 599 took 20 ms, the slowest 47 ms.

**Disk.** 2 million one-recipient transfers took 116 bytes each, compressed, against the 162 of the key and
the row together then. The row has lost four bytes since, to 158 with its key. Each further recipient adds
48 bytes to the row, up to 878 for sixteen. A deleted row takes
space until its file is merged.

**A row per account beside the queue**, for reserved funds or a cancel by hash, would be read and written with
each row of the queue. That is the cost of deciding either in 2.1 the other way. The fee cap needs no such row:
its sum is in the account record, which a request and a payment write anyway.

### 2.5 What bounds the queue

- **Gas.** With one BLAKE2s-128s signature, no metadata and no watchers,
  a delayed request costs 108,812 gas for zero recipients or 145,580
  for one existing recipient. With 450,000,000 gas and 4,096 slots, a
  block can queue 4,096 empty requests or 3,091 one-recipient requests.
- **Schedule.** The longest transfer row waits one week. A watcher can extend
  the deadline to at most two weeks after the original request, even across
  multiple increases. Rows that are already due can wait longer for the release
  budget (4.2). There is no separate cap on the total queue length.

---

## Part 3. The policy change

### 3.1 The policy

Every ChangePolicy carries the [complete proposal](#complete-account-policy).
An omitted role threshold disables that role. To keep the current behavior,
copy every field, including the order of slots and triplets.

### 3.2 One pending slot

`account_policy_states` holds the sender's [policy state](#policy-storage).
A pending change occupies one slot until activation or replacement. A reader
can resolve this slot at any block position without walking the transfer queue.

### 3.3 A policy change, step by step

1. Check the proposed policy, sender, fee and nonce.
2. Authorize the signed index against the active change list. If the selected
   row needs a guardian, use the guardian's policy at this same block position.
3. Apply the [replacement rule](#replacing-a-pending-policy) to a pending change.
4. Take the larger of the selected base delay and the active watcher levels.
   Zero installs the proposal now. Otherwise store the request and initial wait.
5. Charge the fee and advance the nonce. If the request's `stop_actions` is set,
   increase the cancellation count once and set the account's waiting fees to zero.

### 3.4 Replacing a pending change

Compare the two base delays under the same active policy. For example, a
six-hour row can replace a one-day request immediately. Another six-hour
request must wait 300 seconds from the last request, including when its
signers differ. A one-day row cannot replace a six-hour request. The
replacement starts a new wait and uses current alerts.

### 3.5 Outgoing transfers

A change says in its signed `stop_actions` byte what becomes of the
sender's transfers, the same for those that wait and for new ones, delayed
or immediate, from its inclusion until its policy is in force.

| | `stop_actions` set | `stop_actions` clear |
|---|---|---|
| Transfers that wait at inclusion | Canceled | Wait on |
| A new delayed transfer while the change is pending | Refused | Queued under the policy in force |
| A new immediate transfer while the change is pending | Refused | Paid under the policy in force |

A change that cancels does so even when it takes effect immediately. Each
canceled row stays in the queue until the release phase examines its
cancellation count. Its fee stops counting toward the [fee cap](#64-fees)
when the change is included.

A change that keeps transfers leaves the count and the waiting fees as they
are. A transfer it kept, and one taken while it was pending, is released
under the policy in force at its release (4.1): the old policy's watchers hold
it while the change waits, the new policy's from its deadline. Its fee counts
toward the cap of whichever policy is in force; a new policy with a lower cap
takes no new waiting transfer until the kept ones have left.

A stop holds until a proposed policy is in force. A pending change that cancels
is replaced only by one that cancels too. One that keeps transfers is refused in
its place: a stop defends against the keys of the policy in force, and those
keys authorize a replacement. A change that keeps is replaced by either kind,
and one that cancels then cancels what the first kept. A pending change of
either kind leaves incoming payments, alerts and eligible replacements
available.

### 3.6 The policy in force

Use the proposal from its deadline inclusive. Compute the deadline from the
original request timestamp and [watcher history](#watcher-history). A raise
at or after activation cannot undo the change. Resolve each account independently
when it acts as the sender or signs as guardian. Reverting the block restores
the prior state, including the histories used by these reads.

### 3.7 Canceling transfers

A sender can resubmit its current full policy with `stop_actions` set to
cancel earlier requests. The same authorization, fee, replacement and wait
rules apply. This action also cancels earlier requests when the selected
delay is zero.

The demo wallet offers **Cancel all** in Activity for outgoing transfers
waiting for release. It displays the greater of the selected change rule’s
delay and the current watcher delay before signing. The cancellation applies
to the whole account, including transfers outside this browser’s history.

### 3.8 Boundary cases

Check the last second before replacement or activation and the first eligible
second. Check a raise during an extension, a raise exactly at activation and a
replacement that restarts the wait under a different active alert. A refused
request must preserve the pending change and cancellation count. Check a
transfer in the last second a change that cancels is pending and the first
second its policy is in force, and a kept transfer examined on either side of
that second.

---
## Part 4. What a block does with the queue

### 4.1 The release phase

A block's execution starts with it, before the block's first transaction, on the state its parent left. With
`now` the block's timestamp and `budget` starting at `block_release_gas_limit` (4.2):

1. Read the first row of the queue. If there is none, or its release time is above `now`, the phase ends.
2. Read the sender's stored policy and its record. An initial account always pays immediately,
   so a missing policy row fails the block with `BrokenInvariant::DelayedTransferSenderHasNoPolicy`.
   A row copies its sender's cancellation count at its request and the count only grows, so a row
   whose count is above the record's fails the block with `BrokenInvariant::CancelCountAboveSender`.
3. If the cancellation counts differ, the final outcome is **dropped, canceled**,
   which costs the examination and the recipients (4.2). If the budget falls
   short of it, the phase ends with the row unchanged and no watcher read.
   Otherwise remove the row, record the outcome and continue at step 1.
4. Resolve the sender's policy in force at `now` ([3.6](#36-the-policy-in-force)):
   a change that kept the transfer may still wait or may be in force since.
   While a delayed change is less than two weeks old this reads the alert
   histories of the authorizing policy's watchers. If the budget does not cover
   the examination and those reads, the phase ends before any of them. Then
   check that the budget also covers the other watchers of the policy in force
   and the recipients, the rest of a final outcome. If it falls short, the
   phase ends with the row unchanged and those watchers unread. Otherwise read
   the longest current watcher duration for the policy in force.
   An alert raised after the scheduled time still counts if the release
   budget left the payment in the queue until a later block.
   Add it to the original request timestamp. If the result exceeds `now`,
   move the row to that deadline with a fresh sequence number and return to
   step 1. The original deadline already covered the signed row's base delay.
5. If the sender's balance is below the sum of the transfer's amounts, delete the row: outcome **dropped,
   insufficient funds**. Nothing is paid, not a part. Go to 7.
6. Debit the sender, credit each recipient, creating the records that do not exist, and delete the row:
   outcome **released**.
7. Subtract the row's fee from the sender's waiting fees and go to 1. A sum below the fee fails the block
   with `BrokenInvariant::WaitingFeesBelowTransferFee`.

- The phase is a function of the parent's state and the block's timestamp. Nothing in the block's body is
  for it. It runs before the transactions, so an alert or a policy change in a block acts on the releases of
  the next block on.
- What is ready and not reached stays as it is and is first in the next block.

**The request.** A transfer whose wait is not zero is a transfer that waits:

- it is valid only when the sender's balance covers its fee at that block. Its amounts are not held
  against the balance then, whatever they are and whatever the account's other waiting transfers
  promise: a transfer of 200 from an account that holds 100 enters the queue. Nothing is reserved (2.1),
  and the release checks the amounts (step 5);
- its first deadline is the request timestamp plus the larger of the selected
  transfer delay and the longest watcher duration active at inclusion.
- it pays its whole fee at inclusion. No later outcome changes that fee;
- it is valid only when that fee and the account's waiting fees together are within the active policy's
  delayed fee cap (6.4).

A zero wait pays immediately when the sender can fund both fees and amounts.
A triplet can require a guardian even when its delay is zero.

### 4.2 How many a block releases

Releases use `block_release_gas_limit` independently of transaction gas and
slots. They never contribute to the header's `gas_used`. A network must allow
at least 106,000 release gas, enough for 16 recipients and the six watchers
of each of two policies.

| Work per examination | Release gas |
|---|---:|
| Read the request and check cancellation | 10,000 |
| Each watcher read, once, including idle watchers: those of the policy in force and, while a delayed change is less than two weeks old, those of the policy that authorized it | 4,000 |
| Each listed recipient on payment, insufficient funds or cancellation | 3,000 |

Cancellation skips the watcher checks. Account creation costs nothing extra at
release. Stop at the first row whose full final cost would exceed the remaining
budget. A reschedule consumes only examination and watcher gas. For two recipients
and one watcher, a payment or failure uses 20,000, cancellation uses 16,000 and
a reschedule uses 14,000. A delayed empty list still incurs the examination cost.

Each reschedule must extend the deadline to a strictly longer alert duration
measured from the original request. Every examination counts against its own
block's budget, so a burst of due payments can keep later requests waiting.

### 4.3 The header and the block hash

**The body does not change.** No released transfer is listed or carried in a block: every node derives them.

**The header gains one field: `release_commitment`, 32 bytes.**

- The Merkle root covers final releases in examination order. It uses the transaction list's
  tree shape (`starknet-pq-p2p/src/merkle.rs`) with separate leaf, node and empty-list tags.
  Each leaf contains the original 32-byte transaction hash followed by one outcome byte,
  `0x00` for released or `0x01` for dropped. All other tags are invalid.
- A reschedule changes the schedule and contributes no leaf. A block with only
  reschedules has the empty-list root. Both drop reasons produce the same tag.
- A node rejects a block whose commitment disagrees with the final outcomes it derives.
  The header cannot distinguish a difference confined to schedules or drop reasons.
- The block hash covers the header, so it covers the field. `BlockHeader::ENCODED_BYTES` is 160.
- A path proves that an outcome is in the list, and nothing about its position: the header does not carry
  the number of leaves.

**Fast sync (section 8).** A released transfer was authorized at its request, which the proof covers like any
transaction. A release needs no signature, no record and no proof entry.

### 4.4 The API

**`spq_getBlock`** gains:

- `release_commitment`: the header's field.
- With `releases: true`, the `releases` array has one entry per leaf in commitment order.

  | Field | Meaning |
  |---|---|
  | `tx_hash` | Original transaction hash |
  | `outcome` | `released` on payment or `dropped` on cancellation or insufficient funds |

- Each `tx_entries` item has `tx_hash` and, by default, `signer_keys_hash`. This
  single digest covers the two counted lists of scheme-tagged public keys in
  sender then guardian order. With `bodies: true` or `raw: true`, the ordered
  `sender_signers` and `guardian_signers` arrays replace the digest even if the
  body is missing.
  With `bodies: true`, an entry has a decoded `body` or `null` in its original
  position. A known transfer on the current chain also has `effect` alongside
  `body`. Its value is `paid` or `delayed` according to the inclusion block.
  This field is derived locally and excluded from both signatures and commitments.
  With `raw: true`, `raw_bodies` holds the encoded bodies in the same positions.
  Read the latest release schedule from `spq_getTransactionStatus`.

The local `block_releases` row keeps every examined hash and its effect, including new deadlines.
This lets disconnect remove the block's status entries and restore the queue atomically. The
queue keeps the sender. The RPC returns `[]` for genesis and `null` for blocks off the current
chain. A missing row on the canonical chain above genesis is an internal error.

**`spq_getTransactionStatus`** reports the canonical chain at one head, with
`txs_kept_from_height`, the lowest height from which the node still holds that chain's transactions.
A transaction in no block of it from this height up returns `inclusion: null`, even if the node holds
it in the pool. It may be in a block below, which the node pruned.
Submission reports `pool` or `included` on success.

An included transaction has an `inclusion` with the original block hash, height, zero-based
position and depth. The separate `delayed` field is null for an immediate transaction.
A delayed transfer keeps its last scheduled `release_at` even after a final outcome.
While pending, `outcome`, `reason` and `release_block` are null. The final block gives
`released` on payment or `dropped` with reason `canceled` or `insufficient_funds`.
The release block has its own hash, height and depth. Both depths count from the respective
block through the same head, inclusive.

- **The status index.** Each canonical block that requests or examines a delayed transfer
  contributes an entry keyed by transaction hash and block hash. A request stores tag 0 and its
  initial release time as a little-endian `u64`. An examination stores tag 1 and the local
  release effect. Read these entries in chain order to recover the last scheduled time and
  any final outcome. This lookup reads neither the queue nor the sender's policy.
- **Cancellation.** A policy change whose `stop_actions` is set immediately prevents payment. The outcome stays null
  until a release block records `dropped` with reason `canceled`. Disconnecting that
  block clears the outcome, reason and release block. If the policy change remains on
  the chain, the transfer still cannot pay.
- No Merkle path is served. A client that does not trust its node computes one from the block's `releases`.

**`spq_getAccount`** returns `policy_state.in_force` and
`policy_state.pending_change` even for an unused address, where both are null.
When resolving a change requires history, `policy_state.history_watchers`
lists all watchers of this account's authorizing policy in policy order,
including idle watchers. Otherwise it is empty. For guardian signatures,
read the guardian account's own `policy_state.history_watchers` separately.
A pending change reports its triplet index, its `stop_actions`, full proposal, request timestamp,
base deadline (`own_due_at`) and deadline including known watcher raises
(`expected_activation_at`). Once active it disappears from the pending slot.
The account's own `alert` is null or contains `level` and `level_set_at`.
With `include_watcher_delay_level: true` the account result also gives
`watcher_delay_level`, the maximum current alert level among the watchers
of the policy in force at that head, or 0 if none is active. The accompanying
`watcher_alert_levels` lists one level per watcher in that policy's order,
including 0 for idle watchers. Both fields are otherwise absent.
Alert levels and triplet `delay_level` fields are numeric
[delay tags](#triplet-encoding), including in decoded block bodies.

See the [RPC reference](../API.md) for request parameters, response fields
and admission errors.
### Configurable policy replacement in the pool

Only bids at or above the network minimum can replace a pooled transaction.
Compare two valid requests with the same sender and nonce. Recheck the pooled
request at the same head and timestamp before comparing. A stale request
does not compete. Apply the network bid bounds before comparing offers.

`ReplacementBid` gives ChangePolicy precedence over Alert and Alert over
Transfer. Between transfers or between policy changes a shorter
base delay wins regardless of fees. Watcher holds never affect this order.
A lower-ranked action or longer delay loses. The 300-second spacing rule
applies only to changes already included on chain.

For equal delays or two alerts, compare only the signed price per gas. The minimum
replacement bid is the old price plus the larger of one and the percentage increase
rounded up. If this exceeds the integer range or the applicable network maximum,
replacement is impossible (27). A bid below a reachable minimum is underpriced (26).
The total fee can fall when the replacement uses less gas.

After a bid wins, count the new signed transaction against the pool's byte
limit after deducting the sender's current entry. An exact fit is allowed.
If the replacement would exceed the limit, the pool keeps the incumbent.
Reauthorizing a stale copy follows the same rule. Only a new admission can
evict another sender.

A successful replacement drops the displaced transaction from the local pool.
The node does not restore it if the replacement fails. A fresh offer must
pass admission again. Another producer can still include the old transaction.

### 4.5 The pool, admission and templates

These rules govern local node policy.

- **The pool takes all three actions**, transfers that wait included, one transaction per account.
- Admission checks against the head without running the next release phase.
  A release can change the sender's funds in either direction. The block
  timestamp can also activate a new policy. Recheck candidates at execution.
  On a stable, synced head, the producer rebuilds the template on request
  ([working design §6.5](WORKING_DESIGN.md#65-when-the-template-is-rebuilt-and-who-mines-it)).
- Same-nonce competition follows the [pool rule](#configurable-policy-replacement-in-the-pool).
- **A template runs the release phase and then the pool's transactions**
  ([working design §6.2](WORKING_DESIGN.md#62-choosing-the-transactions)). One that fails is dropped
  from the pool. One that does not fit the block stays.
  - **No state is kept.** What a block's own requests store depends on its exact timestamp (part 1), and a
    block found on a template is executed with the timestamp of its header, like any block.

---

## Part 5. Implementation and tests

### 5.1 Transaction format and gas

The [wire format](#policy-transaction-encoding) has one transaction hash per
body and network. Check byte lengths, triplet and scheme tags, malformed list
counts, ordering, distinct keys and all signature bytes. [Inclusion gas](GAS_PRICING.md#inclusion-gas)
depends on the body, the committed keys and the state at execution. A transfer
with one BLAKE2s-128s signer, one existing recipient, no watchers and no
metadata costs 60,580 gas immediately or 145,580 when queued. A missing
recipient adds 1,000,000 in either case.

### 5.2 Node and wallet

The wallet must choose a row supported by its available signers. It signs the
encoded body and sorts keys within each role. The node rechecks the policy at
execution. On a fresh devnet, compare the signer's fee estimate with inclusion,
then observe cancellation and an alert-delayed payment through transaction status.

With checks off, the demo wallet can submit an unsigned policy draft as a
decoder test. The test encoder requires the ledger decoder to reject the policy
or one of its list lengths. The RPC decodes the body before authorization, so
this path tests the refusal without signing or reserving a nonce. Valid policy
bodies still follow the usual signing path.

### 5.3 Authorization and recovery checks

Check each optional role disabled and enabled. Exercise guardian-only, shared
and owner-only rules. Check exact counts and reject duplicated keys within one
role, unused signatures and a slot the protocol would skip. Changing the
guardian's own policy can change which keys the guardian must supply.
### 5.4 Queue and execution checks

- Property: applying a block and undoing it leaves the state as it was, with a queue, reschedules and policy
  changes in the generated blocks, and with timestamps on both sides of a time a change is due.
- A block increases total supply by the subsidy alone. Releases move amounts and
  create or destroy none.
- Property: the release phase of any state and timestamp never exceeds its budget and never releases a row
  whose time is above the timestamp or whose count is stale.
- Property: once the policy a change gives is in force, it stays in force at every later block until
  another change replaces it, across alert raises, decreases and clears.
- Check releases a second before the deadline and at the deadline on the same parent state.
  A change of timestamp alone can change the release commitment.
- Differential: both `Storage` implementations on the ordered read.
- A transfer with zero recipients advances the nonce and pays the fee once,
  even when an alert delays it. A listed recipient with a zero amount is refused.
- The release phase stops at the first row that does not fit: with a heavy due row first and a lighter one
  behind it, neither is released if the remaining budget cannot cover the heavy row.
- A due row whose sender cannot pay the amounts pays nothing. The commitment records
  `dropped` and the status index records `insufficient_funds`.
- A transfer that pays in its block is accepted when its balance covers the fee and the amounts
  exactly, and refused a unit short. A transfer that waits is accepted when its balance covers the
  fee exactly, whatever its amounts, and refused a unit short.
- Property: after any block an account's waiting fees are the fees of its queue rows whose count is current,
  and no request raises them above the cap of the policy in force. A request that reaches the cap exactly
  is accepted, and one a unit above it is refused.
- A repeated policy with `stop_actions` set raises the cancellation count and blocks new transfers,
  delayed and immediate, for its wait. A queued transfer it cancels is dropped at its next examination.
  With it clear, the count and the waiting fees stay, new transfers are taken under the policy in force,
  and a kept transfer is released under the policy in force at its release: held by the alert of a
  watcher the pending proposal drops, and not by it once the proposal is in force.
  A change that cancels replaces one that keeps and cancels what it kept. One that keeps is
  refused in place of one that cancels, before and from the second an equal delay may replace,
  and changes nothing: transfers stay refused until the change that cancels is in force.
  On a state seeded with the count one below its maximum, a change is accepted
  and the next one is refused and writes nothing.
- The heaviest release, 16 recipients and twelve watcher reads, takes the whole of the smallest
  release gas limit a network may have.
- Check the boundaries in 3.4 and 3.8.
- A broken invariant, on a state seeded to break it: a queue row whose sender has no policy row, and one
  whose fee is above its sender's waiting fees, give the typed error and write nothing.
- Check alerts at request and release, including raises that extend an existing
  deadline. Check an unchanged level, an early decrease, a clear at the first
  eligible second and a disabled watcher. A reschedule preserves the request time.
- Check both price boundaries, including alerts above the transfer and policy maximum.
- Check exact roots for the empty list, one payment and an odd number of final outcomes.
  A reschedule alone gives the empty root. A proof fails for another hash, outcome or header.
- The flow on a running devnet (`scripts/verify-devnet.sh`): a delayed transfer that is
  released, one that is canceled by a trivial change, one that is dropped for funds.

---

## Part 6. Roles and fees

### 6.1 Accounts with no guardian

Each configured row needs at least one owner signature when no guardian
is available. A row may independently delay a transfer or a change.

### 6.2 Recovery

A change triplet with `guardian_required = true` and `owner_threshold = 0`
lets the named guardian install replacement keys using its own guardian
threshold. The existing policy chooses the wait. Losing the owner's keys
does not create this authority.

### 6.3 Watchers and alerts

An account opts into issuing alerts by setting a positive watcher threshold.
Any account may follow it, including itself. Publishing an alert updates one
watcher row, independent of the number of followers. The level persists
until an authorized transaction changes it. See [persistent watcher alerts](#persistent-watcher-alerts)
and [watcher history](#watcher-history).
### 6.4 Fees

- Every action pays its fee from the sender's balance, in the block that includes it. A transfer that waits
  pays everything then. Only its amounts move at release (4.2).
- The fee is `gas × price`. The block's reward address receives it in full.
- All actions must meet `min_price`. Transfers and policy changes may bid up to
  `max_price` inclusive. Alerts have no upper price bound. The network enforces
  both bounds in admission and block execution.
- **The delayed fee cap.** A fee leaves the account when a transfer is included, before the owner can react
  to one a stolen key signed. The policy caps the total fees of the transfers that wait at once, so a key
  that can only send delayed transfers can burn at most the cap before the first of them is released
  or dropped for funds.
  - A transfer counts from its inclusion until it is released or dropped for funds, through every
    reschedule. A policy change whose `stop_actions` is set cancels all of them and frees the whole
    cap when it is included, not when it activates.
  - A transfer that a watcher's alert delays counts too. One that pays immediately, a policy change and an
    alert do not.
  - A block's releases free their fees before its transactions run. Admission checks against the head
    (4.5), so it refuses a transfer that would fit only after the next block's releases.
  - A new policy's cap applies once that policy is in force. After a change that canceled, the waiting
    fees are zero then, because it canceled the earlier transfers and blocked new ones. After one that
    kept them, their fees still count: under a lower cap they can be above it, and no transfer that
    waits is taken until releases bring them far enough below.
  - Wallets propose 10,000 STRK (`DEFAULT_DELAYED_FEE_CAP`).

## Part 7. Remaining work

The [gas schedule](GAS_PRICING.md) sets the default prices and budgets. Sustained
throughput under simultaneous payments and releases needs measurement.
The native verifier checks every supplied signature. The proof path covers
a subset of authorizations. [WORKING_DESIGN.md](WORKING_DESIGN.md) describes
the current coverage and the verification needed for other entries.
