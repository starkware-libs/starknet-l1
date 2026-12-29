# Starknet L1 — P2P design (the agents' working document)

**A working document of the coding agents, not a specification.** They keep it in step with
the code: it records the protocol as the code implements it today. It is
not an official Starknet document, nothing in it is final, and it changes without notice.

Principle: standard plumbing (transport) is reused from established chains; our effort
goes into the protocol's new parts (transaction relay, transaction pool, block relay, state validation, PoW).

**Basis.** The decisions this document builds on. Later items are numbered on from them.

1. No batches. A block holds a list of transactions; the header commits to it with a simple Merkle tree (hash
   function to be decided).
2. Each transaction carries all signatures required by the selected rule. Nodes verify them on arrival (item 21).
3. Every transaction in a block is valid: the correct nonce and a sufficient balance. An invalid transaction is not
   included; a block holding one is invalid.
4. The block executor is part of the node and holds the state in a cache. The state is also kept in storage: a
   restart loads it. The account record holds a balance, a nonce and the fees of the waiting
   transfers. Policy state and watcher history have separate rows (item 29).
5. No state root anywhere in the protocol.
6. A block is reverted from its undo record (item 15).
7. The state (as item 29 has it) is validated only for blocks of the most-work chain. A fork is validated when
   the node moves to it.

To keep it simple:

8. An account has a single live transaction: the one with its next nonce. A transaction with a later nonce is
   refused; the wallet sends it once the previous one is included.
9. One transaction per account is a rule of the pool only, not of block validity (item 13).
10. The pool checks a transaction against the current head. A node can still validate a block
    containing a transaction it refused or replaced. It requests any missing signed copies from peers.
11. Each transaction pays its signed `price` per gas. The reward address receives the
    full transaction fees and the block reward, which shrinks with the height under a fixed total (6.4).
12. The chain starts from a fixed genesis block and an empty state; the first rewards are its first balances (6.6).

Nonce, balance, fees, gas and authorization:

13. The pool accepts one transaction per sender at the head's nonce. A block can include
    several with consecutive nonces. Both require the sender to cover the debit in the
    state being checked.
14. The sender signs one `price` in STRK base units per gas. The fee is the gas used at
    inclusion times that price. The total can change if the state changes after signing.
15. Gas depends on the body, the committed signing keys and the state at execution.
    Creating an account costs more than updating it. A block is undone from an undo record the node keeps
    for it: the records the block overwrote and the addresses of the records it created (the layout
    of the record is item 27's). The amount of a transfer is positive (4.1). Every amount is a
    128-bit whole number of base units, and one STRK is 10^18 base units
    (`starknet_pq_ledger_core::UNIT_DECIMALS`): the decimals of STRK on Starknet, so that one STRK is the same
    number of base units on both layers. This document had not stated the decimals before; if the
    implementation design says otherwise, it wins. No rule of the ledger reads them: only what says
    an amount in another unit does (6.8).
16. Owner and guardian signatures use the same scheme-specific charges for verification and bytes.
17. Signature verification uses the supplied keys and transaction hash. A reorg cannot change
    that result. Execution separately checks the keys against the sender's and any required
    guardian's policies in force at that point in the block (4.1).
18. For ordinary peer offers the node checks state and replacement rules before verifying
    signatures. A copy listed by a pending block can skip those admission checks (4.4).
    Banning a peer for an invalid signature is node policy (4.8).

Network bid bounds:

19. **First-price fees.** Genesis commits to `0 < min_price ≤ max_price`. Every action must
    meet the minimum. Transfers, including empty and delayed ones, and policy changes must
    also meet the inclusive maximum. Alerts require an explicitly enabled watcher role and
    have no upper price bound. The default bounds are 100,000,000,000 and 1,300,000,000,000,000
    base units per gas. The demo wallet and simulator start at the minimum.

For authorization proofs (section 8):

20. **Authorization proofs.** A proof attests which keys
    signed each transaction of a list. It carries no state root and proves no execution: the Nonce, Balance and
    Gas rules are still checked by executing the blocks. Its output is a
    digest of entries, one per signature, which are never sent: a node derives them from the blocks and its own
    state (8.1, 8.3).
21. Item 2 stands in the code: a node verifies the signature of every transaction it accepts (4.4). In the
    design of section 8 (8.5), a node that syncs checks the Authorization rule of the blocks of an
    interval by a proof for the transactions the proof covers, in place of their signatures, and by
    the signatures of the rest, which it fetches whole (8.2, 8.3, 8.5). Block validity does not change: a
    block is valid by the rules of 4.1 alone, and a proof is only another way for a node to check the
    Authorization rule of blocks on its chain. A block commits to `tx_hash`s, not to authorization bytes
    (2.0), so the rule asks that a valid authorization exist; a proof shows that one does.
22. **Proving is not a protocol role.** Anyone may prove; nodes trust no prover. In the design of
    section 8 every node has a verifier (8.8), and keeps and serves the chain proof (8.4, 8.7). Of that, a node
    with a verifier asks its peers for proven ranges over the blocks it holds, verifies, stores and serves them
    (8.5), and one that is behind, with its proven chain ending at its head, syncs an interval from
    them; one whose proven chain ends below its head syncs by signatures (8.11).

To mine with Bitcoin's hash rate:

23. Proof of work is merge-mined with Bitcoin. A block is mined by a Bitcoin-format block header carrying
    SHA-256d work, whose coinbase transaction commits, in the standard merged-mining (AuxPoW) slot of the chain's
    ID, to the block hash (6.1), as merge-mined chains since Namecoin do. So the header has no nonce, and the
    proof of work is not the hash `H`. The block hash does not cover the
    AuxPoW: a block is the same block under any AuxPoW, and an AuxPoW that fails is held against the peer that sent it,
    never against the block. An AuxPoW names nobody: whoever does the work is paid only by being the producer, whose
    reward address the header carries (6.4). So the hash a pool is given to mine on is the block hash itself.
24. A producer does no proof of work: a **miner** does it for its blocks. A miner is no node. By the two
    calls of 6.8 it asks a producer for a **block candidate** that pays the address it names, searches for a
    proof of work for the candidate's block hash, and hands the proof in; the producer has a block once a
    proof passes (6.5). A candidate carries no work and is never relayed. The protocol pays a miner nothing
    apart from that: the reward goes to the address the candidate's header names, which is the one the miner
    gave.

For the memory a node holds for pending blocks:

25. A pending block is forgotten a few block intervals after it was first received (4.5 step 8). It can go
    sooner: the transactions held for pending blocks alone are kept in memory, under a cap
    (`max_held_bytes`), and past it pending blocks are forgotten, the deepest first, then the oldest (4.5 step 8,
    4.9), a header sync's too (3.5 step 4). Without the cap a peer could make the node hold the pending caps'
    worth of full blocks in memory.

For bodies without authorizations (section 8.7):

26. **Bodies and authorizations.** All copies of a transaction share one body.
    A node serves it with `GetBodies` even when a proof stands in for the signatures (8.7).
    During proof sync the node fetches only missing bodies for covered transactions.
    It reuses each stored entry, signed or proven. For a new entry it stores the
    signatures for the listed keys if the pool or a pending block holds them at
    commit time. Otherwise it stores a proven mark (8.5, item 35).

For the undo record (sections 4.2 and 5.1):

27. **The undo record is a list of state rows.** The undo record of a block is the earlier value of every state row the block
    wrote: one entry per row, however many times the block wrote it, in key order, where a row that did not exist
    before the block is marked absent. Reverting writes each earlier value back, which deletes the rows that were
    absent. The layout takes rows of any state table without a change to `revert`. The tables are two groups: the **execution state**, which is
    what the rules read when a block is applied (`accounts`, the queue of delayed transfers and the other tables of item 29, and `account_policy_states` of
    item 31), and **node storage**, which is every other
    table. The undo record is node storage: no rule reads it, and the executor, which reads the execution state
    alone, is handed it by the node.

The [account design](ACCOUNT_TX_DESIGN.md) details the rules implemented in
`starknet_pq_ledger_core::transaction` and `starknet_pq_ledger_core::account_policy`.

28. **Accounts, actions and signatures.** A funded address starts with the
    [initial policy](ACCOUNT_TX_DESIGN.md#complete-account-policy). Its owner can
    pay or change the policy immediately with the key that derives the address. The initial
    guardian threshold is one. Alert authority starts disabled. Later key
    rotation preserves the address.

    A [policy](ACCOUNT_TX_DESIGN.md#complete-account-policy) stores 1–12 logical
    keys. A guardian threshold is at most six, even for a policy with twelve
    keys. Owner and watcher thresholds can use all twelve. Within each [logical key](ACCOUNT_TX_DESIGN.md#logical-keys), select
    the first safe slot, falling back to the first slot.
    Transfer and ChangePolicy each have their own ordered list of 1–6
    [triplets](ACCOUNT_TX_DESIGN.md#triplet-encoding). Each row specifies a
    guardian requirement, an exact owner count and a base delay. Every action
    signs the [body](ACCOUNT_TX_DESIGN.md#policy-transaction-encoding) under
    `SNPQ/TX/v0` with the chain ID supplied locally. Item 35 describes
    the separate block commitment to the public keys.
For the state of the account design (sections 4.2 and 5.1; the node storage layout design):

29. **Account state.** An account record contains the balance, the nonce, the waiting fees (the sum of
    the fees that the account's queued transfers paid, without those a policy change canceled) and the
    cancel count, which each policy change of the account that cancels transfers raises by one.
    The `watcher_history` table stores the optional active alert and bounded
    raise history of each watcher. The `account_policy_states` table holds policy
    state (item 31). Two state tables hold the
    transfers that wait: `delayed_transfers`, the **queue**, has one row per transfer under the key
    `(release time, sequence number)`, and `delayed_meta` has the next sequence number. A row holds the hash
    of the transaction that requested the transfer, its sender, the timestamp of the request, the sender's
    cancel count at the request, the fee it paid, the number of recipient records it paid to create, and the
    transfers. The release time in a key is the time the row is next examined, not a promise: the release
    phase (item 30) computes the release point again when it examines the row. Nothing is reserved: the
    amounts stay in the sender's balance until a block releases the row.

For the rules of the account design, which the state of item 29 is laid out for
(`docs/agents/ACCOUNT_TX_DESIGN.md` has the reasons and the cases; the node storage layout design). The
executor holds them (`starknet-pq-p2p::tx_execution` and `release_phase`), and the node applies every block
through them (`Executor::apply_block`, item 34):

30. **Who signs, what waits, and what a block does with the queue.**
    - **Authorization.** A transfer or change signs a zero-based index into its
      active list. Supply exactly the row's owner count. If it requires a guardian,
      supply exactly the guardian's own enabled guardian threshold. Otherwise leave
      that list empty. The guardian alone may sign a row with zero owners. An
      alert uses the sender's enabled watcher threshold and an empty guardian list.
      Count distinct logical keys within each role. A key shared by the two accounts
      may sign once for each. See [signature checks](ACCOUNT_TX_DESIGN.md#signatures-under-an-account-policy).
    - **Deadlines.** All times use exact block seconds. For a transfer or change,
      add the larger of the row delay and the longest active watcher duration to
      the request timestamp. A zero wait takes effect in the same transaction.
    - **Transfers.** Allow 0–16 payments with a representable sum. Each amount
      must be positive. An empty list lets the sender advance the nonce without
      paying a recipient. The usual fee, delay and cancellation rules apply.
      Exclude the sender and require strictly increasing recipient address bytes.
      An immediate transfer must cover fees and amounts. A delayed request
      requires the fee alone and enters the queue with the current cancel count.
      The sender can spend its balance while waiting. A pending policy change
      whose `stop_actions` is set blocks new outgoing transfers, delayed and
      immediate, until activation. Under one that keeps transfers they are taken
      as the policy in force has them.
    - **The delayed fee cap.** A delayed request is valid only if its fee and the
      account's waiting fees together are within the active policy's
      [cap](ACCOUNT_TX_DESIGN.md#64-fees). (A departure. The implementation design
      limits only the price of each transaction. A stolen key whose transfers all wait
      could then burn the whole balance in fees before the owner can act.)
    - **Policy changes.** A proposal carries a signed `stop_actions` byte, 0 or 1
      ([what it decides](ACCOUNT_TX_DESIGN.md#35-outgoing-transfers)). An accepted
      proposal that sets it increments the account's cancel
      count, invalidating all earlier queued payments, and sets the waiting fees to
      zero. Such a proposal is refused once the count is at its maximum, 2^32 − 1.
      One that clears it changes neither, and the queued payments wait on. A shorter base delay
      replaces a pending change immediately. An equal one requires at least
      300 seconds since the pending request. Reject a longer one. Reject one that
      clears `stop_actions` in place of a pending change that sets it, whatever
      its delay. Replacement starts a fresh wait (item 31).
    - **Alerts.** A watcher changes its own level immediately. Reject an unchanged
      level. Increases start a new wait. Lowering or clearing requires the current
      duration to have elapsed since the last change. A clear removes the current
      timestamp. A positive level persists until changed. See the
      [alert rules](ACCOUNT_TX_DESIGN.md#persistent-watcher-alerts).
    - **The release phase.** A block starts, before its first transaction, by examining the queue
      (`starknet-pq-p2p::release_phase`). The phase is a function of the state the parent left and the
      block's timestamp. Process due rows in order until the next final outcome would exceed
      [the release budget](ACCOUNT_TX_DESIGN.md#42-how-many-a-block-releases).
      A cancellation count mismatch drops the request first.
      Otherwise resolve the sender's policy in force at the block (item 31), which
      a change that kept the request may have replaced since it was made. If the
      original request time plus the longest current duration of that policy's
      watchers is later than this block, reschedule the row at that time with a
      fresh sequence number. Drop it for insufficient funds when the sender's
      balance is below the sum of its amounts, and then nothing is paid, not a part; **released**
      otherwise: the sender is debited and each recipient credited. Either way the
      request's fee leaves the sender's waiting fees. A cancellation had already
      freed it, and a reschedule keeps it.
      Releases charge no additional fee and add nothing to the header's `gas_used`. The
      header's `release_commitment` is the Merkle root of final outcomes in order (6.1), and a block whose
      field is not what the node's own phase gives is invalid. A state that breaks its own rules under
      the phase (a row whose sender has no policy row or a lower cancel count than the row's, a fee above
      the sender's waiting fees, amounts that do not fit, a credit that overflows a recipient's
      balance) makes the block invalid with a typed failure; no substitute is used. A transaction's
      credit that overflows is the same broken rule: the amounts come out of the sender's balance,
      and a network's whole supply fits a `u128`.
    - **Gas.** The header commits to the sum of inclusion gas. Charge each
      transaction against its position after releases and earlier transactions.
      [Inclusion gas](GAS_PRICING.md#inclusion-gas) prices the body and both
      role counts, then each committed key by scheme. Replay needs no signature bytes.
      Charge for the sender, any signing guardian and each distinct watcher needed
      to resolve those policies or set the delay. Loading an unused row costs nothing.
      A delayed transfer prepays credits, absent recipients and its queue entry.
      Policy growth compares the encoded proposal to the policy in force.
      An alert pays a flat charge for its level and history update.
      The shared calculation is `starknet_pq_ledger_core::inclusion_gas::calculate`.

      A watcher can raise or clear an alert between admission and execution,
      changing the inclusion gas of a transfer. A pending change can activate and
      change the required signatures. A guardian can change its own threshold.

    **Checks and parameters.** Check the body against the price bounds
    before signature verification and replacement. Execution enforces the same bounds, checks
    the nonce and authorizes the action under the policies in force at its block position.
    `FeeParams` sets the price bounds. `DelayParams` sets the block release budget.

31. **One stored policy and one pending change per account.** The
    [policy state](ACCOUNT_TX_DESIGN.md#policy-storage) stores the full policy,
    including scheme-tagged public keys, and an optional
    pending change. The first proposal installs immediately. Subsequent
    requests carry a full replacement. When a change waits, store its selected
    index, its `stop_actions`, proposal, request timestamp and initial effective delay.

    `AccountPolicyState::in_force` resolves a pending change at the point of use.
    [Watcher history](ACCOUNT_TX_DESIGN.md#watcher-history) extends a pending
    deadline only for raises strictly before that deadline. Each extension
    measures from the original request time. A raise at activation or later
    cannot revive a pending change. A read after activation returns the proposal
    and no pending change. The next accepted change updates the stored row.

    A watcher stores at most 175 raises. Every successful Alert prunes raises
    older than two weeks at the block timestamp. A nonzero decrease keeps
    the last raise even if expired, to validate the lowered level. Only a
    raise appends. Alert execution updates the watcher independently of
    how many accounts follow it. Each policy can name up to six watchers.
32. **Timestamp rules** (6.3). The difficulty adjustment reads header timestamps, so they
    need rules. A header's timestamp is greater than its parent's, where Bitcoin
    asks for more than the median of the previous 11, and at most `MAX_BLOCK_TIMESTAMP`, so that no time a
    rule computes from it overflows; and a node does not accept a block stamped more than `F`
    ahead of its clock, 30 seconds where Bitcoin has two hours.
33. **Bounds on a transaction** (item 30 has an action's gas).
    Besides the Gas rule of block validity, the encoding bounds a transaction's
    size. A transaction body holds up to 16 transfers, a policy change or an alert, and its optional
    metadata (item 36). A transfer carries one two-byte token ID for the batch,
    then a one-byte count and up to 16 entries of 48 bytes each.
    The delayed row uses the same count. General lists and byte strings
    retain four-byte lengths. The largest body is a full proposal with metadata
    (1,184 bytes). `Transaction::MAX_ENCODED_BYTES` adds two one-byte counts
    and up to twelve sender and six guardian authorizations at the largest
    supported size. A test checks that the resulting maximum fits in 1 MiB.
    The current schemes fit the separate default 1 MiB HTTP request limit
    even with hex encoding and the submission envelope.
    The Txs reply limit uses this same bound. A transaction's
    gas is at most `MAX_TX_GAS` in every state, since every field it charges is capped; a network's
    `block_gas_limit` is at least that (a node refuses to start on a lower one, `ConfigError::BlockGasLimit`), so
    every transaction fits a block of its own and no rule bounds one transaction's gas (4.1, Gas rule). The values
    are placeholders. The encoding's bounds give every length read from a peer a cap before anything is allocated
    for it.

34. **Running the account rules.** The node, wallet and signer use
    `starknet_pq_ledger_core::Transaction` throughout.
    - **Arrival.** Decode the body and two role lists. Check the body and verify
      the signatures over the network-specific hash (4.4). A pending block needs
      the exact keys committed in its transaction list, even when the transaction
      fails local admission at the current head.
    - **Admission.** `Executor::check_action_at_head` checks the head state and
      timestamp without running a release phase, under the unsafe schemes of the
      next block's upgrade (item 38). The next block may change
      balances or activate a policy. A wallet can retry after that block.
      A state-dependent rejection carries no peer penalty. Recheck affected
      senders when the head moves, and every sender in the pool after undo or
      when the next block follows another upgrade.
    - **Replacement.** The pool holds one transaction per sender. Recheck the
      incumbent before comparing. For the same nonce, ChangePolicy outranks
      Alert, which outranks Transfer. Among changes or among transfers, shorter
      base delays win. Each bid uses the base delay from authorization at the
      head, excluding watcher extensions. Ties and competing alerts require
      the configured bump on the signed price. See [pool comparison](ACCOUNT_TX_DESIGN.md#configurable-policy-replacement-in-the-pool).
    - **Templates.** `Executor::build_block` runs the release phase and then the pool's
      transactions in block order (6.2), at the template's timestamp, until the block is full.
      It gives the transactions the template holds, their gas and fees, the release
      commitment, and the transactions that failed. These leave the pool
      (`NodeMetrics::txs_dropped_in_template`), and those that did not fit stay.
      The producer keeps the signed copies needed by earlier mining candidates on the
      same head (6.5, 6.8). A build that finds the state broken yields no template: its
      release phase fails, a transaction it executes meets a broken invariant, or its fees
      overflow their sum. The node logs the failure at each such build.
    - **Blocks.** `Executor::apply_block` executes each transaction under the keys
      its block lists (4.4 step 3), whether the corresponding entry holds verified
      signatures or a proven mark (8.7).
    - **Signer resolution.** Execution maps the listed public keys to logical
      key positions under the policies in force, and refuses a transaction with a key that
      does not resolve. Whether a proof covers a transaction is another question, which the
      schemes of its listed keys answer without the state (8.2).
    - **Devnet.** Genesis gives the demo faucet and the simulator source 10 billion STRK each.
      Each simulator funds its own worker accounts using transfers. Anyone can derive the keys of
      its accounts, unless it is given the source's private key in a file (`--source-key-file`): it
      then derives the seeds of all its other keys from that key's seed
      (`SeedSource` in `starknet-pq-devnet-accounts`). Anyone can derive a devnet's source key too.
      The testnet's was made in secret, and its simulator does not start without the file. Worker
      indices start at zero in each instance. By default, even accounts keep the
      initial policy and odd accounts install a policy with account 0 as guardian for transfers.
      The first transfer and change rows wait ten minutes at indices 1 modulo 4
      and thirty minutes at indices 3 modulo 4. The first change row requires
      only the owner. Account 5 adds a guardian-only recovery row.
      Before funding workers, the simulator checks their first cycle at the minimum
      price. It bounds each order using its signing schemes and accounts for principal
      promised to queued payments. An intentional overdraft needs only its fee.
      With `single_key` enabled, every worker keeps its own initial key and sends
      only immediate transfers. The simulator signs and submits them normally.
      Workers cycle through the four signature schemes unless `scheme_probabilities`
      assigns them integer percentages totaling 100. The simulator
      draws once per worker from the chain ID, simulator ID and worker index.
      These percentages describe workers, so transaction shares can differ.
      Both options are fixed at startup. Changing either can change addresses
      and require fresh funding. Resizing preserves the existing workers.
      The live `target_tps` is shared equally among `simulator_count` instances
      (default one). Helm sets 2 TPS in total by default. A reload respects
      the interval since the last signing job started.
    - **Wallet.** The development wallet follows the active policy at the head.
      It selects the transfer row and the required logical keys for each role.
      It signs with the slot of each key that the next block asks for, by
      `unsafe_schemes` below, and reads the list again at each new head. Policy changes
      and guardian-only recovery can give each new key a primary and a backup
      from different hash families. The backup does not add an owner.
      With checks on, the wallet waits for a pending change to activate before
      submitting outgoing transfers. After rollback the wallet reads the
      restored policy before selecting keys.
    - **Signature schemes.** `spq_getNetwork.unsafe_schemes` lists those that
      are unsafe in the block after the head (item 38). A devnet's funded
      accounts take the four schemes in turn, in the order of their tags, using
      their index within a scheme for key derivation.
    - **API.** `spq_getNetwork.tx_versions` lists accepted versions, currently
      `[1]`. `spq_getBlock` returns ordered transaction entries. With the default
      network parameters, a full block with decoded bodies, raw encodings and
      final releases fits the default 32 MiB response limit. More transaction
      slots or a larger release budget may require a higher limit. A batch
      shares the limit. An unknown block returns `null`. A block whose
      transaction list the node pruned (5.6) returns `BLOCK_PRUNED` (37).
      Any other known block missing its transaction list returns
      `-32603` (internal error). Decoded bodies
      carry their version and action, with a triplet index for a transfer or
      change and a level for an alert. A change carries the complete proposal.
      A decoded canonical transfer has a sibling `effect` field, `paid` or
      `delayed` at inclusion. The release schedule is available through status.
      `spq_getAccount` returns the policy in force, optional
      pending proposal and the account's own alert at the head. With
      `include_watcher_delay_level: true`, it also returns `watcher_alert_levels`
      in active policy order (zero for idle watchers) and `watcher_delay_level`,
      their maximum or zero for an empty list. Triplet `delay_level` and alert `level` use
      numeric wire tags throughout the API. Reading an unused address returns
      the initial policy with null `in_force` and creates no row.
      See [the API](ACCOUNT_TX_DESIGN.md#44-the-api) and [RPC errors](../API.md#rpc-errors).

35. **A block commits to the copy of each transaction it holds.** A transaction's
    hash covers the chain ID and body. Each entry of a block's transaction list is the
    hash with the ordered, scheme-tagged public keys of the sender and guardian (`tx_entry`, 2.0).
    Each leaf commits to the transaction hash and one digest of both signer lists (6.1).
    This lets a client check the ordered transaction hashes against a trusted header
    without downloading the keys. `BlockAnnounce`,
    `BlockTxHashes` and the table `block_txs` carry the entries,
    so a node that holds a body without its signatures can still recompute and serve a block's commitment.
    A producer lists each transaction with the keys of the copy it executed. Pending
    blocks wait for their own entries (4.4 step 3, 4.5 step 5). `GetListedTxs` requests
    those entries (2.3). A reply signed by other keys is refused before reading state
    (4.4). The listed keys are also what a proof must cover (8.2, 8.4).
    Each `spq_getBlock` entry pairs `tx_hash` with `signer_keys_hash` by default.
    With `bodies=true` or `raw=true` the two ordered lists replace the digest.
    A prover uses the listed copies (8.9).

    Every stored block, on any fork, has the body and a signed or proven entry for
    exactly the keys it lists. The node writes the block, any new rows and the index
    together (5.1, E3). Blocks listing the same hash and keys share the entry, even
    if a later copy has different signature bytes. Different keys have separate
    entries. A chain switch leaves all these rows in place (E4, E5).

36. **A transaction may carry 32 bytes of metadata, which no rule reads.** Every body ends
    with a little-endian `u16` length followed by that many bytes. Only 0 (absent) and 32
    decode. The length and bytes enter the signed hash and count toward gas.
    `spq_getBlock` shows the metadata. No account state holds it. The new length and
    transfer token ID change the encoding in place. Every node with pre-change chain data,
    including testnet and devnet nodes, must restart with a fresh data directory. Rebuild
    and re-sign pending transactions because their hashes change.
37. **A header states its height** (decided 2026-12-16). `height` is a field of the header, after
    `parent_hash`: 0 for the genesis block and the parent's plus one for every other, so the block hash
    covers it. Bitcoin's header has none and a node there counts it; Ethereum's has `number`. It is here so
    that a header given without its ancestors, as a light client or a reader of a chain proof is given one,
    says where it is in the chain, and so that a rule keyed on a height can be checked on one header. A
    header at another height is refused (4.5 step 3). A node builds its genesis header from its
    config and rules (6.6). Its height is always 0.
38. **An upgrade changes the rules at a height, and every header names the upgrade it follows** (decided
    2026-12-22). A network's upgrades are a list in its code (`starknet_pq_p2p::upgrades::Upgrades`): each has
    an ID of four random bytes, the first height under its rules and `min_version`, the lowest protocol version
    whose software knows it. The first is in force from genesis. A block at height `h` follows the last upgrade
    whose height is at most `h`. `upgrade_id` is the first field of the header, and a header with another ID
    than its height's is refused before any other rule is applied to it (4.5 step 3). So nodes that disagree on
    an upgrade part at its height, and each side tells the other's blocks from invalid data, as long as it can
    decode the message and has the header's parent. A message in an encoding it cannot read is malformed to it
    (4.8). The devnet and the testnet have the launch rules alone. No command-line flag sets a height, because a
    node with a height of its own leaves the network there.

    The genesis header carries the first ID. Neither it nor the genesis config digest names a later upgrade
    (6.6), so a release that adds one keeps the network and its data directories. A rule that an upgrade changes
    moves into the list's entries with that upgrade. `ConsensusRules` defines the difficulty and block
    reward formulas and encodes their launch parameters for the genesis config digest. The genesis
    header carries the starting target and timestamp, which `next_target` receives in `GenesisParams`.
    The proof format cannot follow the list, since one chain proof spans many heights (8.11).

    A node refuses a peer whose version is below the `min_version` of the next block's upgrade (2.1), since the
    peer cannot give or take that block. A node further behind still accepts older peers and syncs from them.
    Peers that were connected before need no rule: each side sends the other its new head, and closes the
    connection on a header with another ID. A node logs a warning, once per run, if at a handshake more than half
    of the connected peers it dialed announced a newer version than its own. Peers that dialed it do not count,
    since anyone can open many such connections.

    A node that upgrades late has stored blocks of the old rules from the upgrade's height on. It refuses to start
    on them (E9), and so does a node put back on an older release after the height. No code undoes the blocks, and
    a running node never stops itself. `docs/DEVNET.md` ("Upgrading a network") says what the operator does. If the
    whole network missed the height, the next release sets a new ID at a height above every stored block, so that
    those blocks are valid under it.

    An upgrade names the signature schemes that should no longer sign, because one of them may be broken
    (`unsafe_schemes`). From the upgrade's height on, a key signs with its first slot of a safe scheme, or
    with its first slot if none is safe ([logical keys](ACCOUNT_TX_DESIGN.md#logical-keys)). A waiting
    payment signed by a slot that this no longer selects leaves the pool once the next block follows the upgrade
    (E6), and its owner signs it again. A key without a safe slot still signs, so its signature can be forged: an
    account is protected only while such keys, alone or with a guardian that can be forged too, cannot fill a row
    of its policy. Transfers and policy changes that already wait go on, forged ones too, since a release reads no
    signature. The owner can stop them with a policy change signed by a safe slot, and a watcher can hold them with
    an alert, but only in a block before the one where they are due: a block applies what is due before its first
    transaction (item 30).

    Rules for whoever adds an upgrade. The code checks only that the first is in force from genesis,
    that the heights increase, that no ID repeats and that the node's own version is at least every `min_version`:
    - It gets a new random ID. Until a block carries that ID, a release may remove the upgrade, or replace it by
      one with a later height, a new ID and a higher protocol version. After that it is never removed, and its
      ID, height and rules never change.
    - Its release raises the protocol version, and `min_version` is the new one.
    - A scheme is marked unsafe only by an upgrade, since the old rules can want a key's first slot and the new
      ones its second. An upgrade copies the unsafe schemes of the one before it, unless it is meant to clear one.
    - If a signed transaction would mean or cost something else under it, or the chain of the old rules may live
      on with coins of value, it also raises the transaction version. The version is then checked by height both
      ways: the new one is refused below the upgrade's height, and the old one from it on.
    - Below its height, the new release refuses what an older one cannot decode or would refuse, such as a new
      action or a new scheme in any slot of a key. Otherwise the chain splits before that height.
    - If it narrows the price bounds or raises the transaction version, it first settles what happens to
      transactions signed long before they are sent, such as a bridge's releases: one that can no longer be
      included holds up every later nonce of its account.

The `Storage` trait has in-memory and on-disk implementations. The ledger crate
(`starknet-pq-ledger-core`) defines transactions, signatures, account records and gas.
It shares canonical encoding, the ledger hash, addresses, block hashes and heights
with miners through `starknet-pq-primitives`. Every network accepts every signature scheme of the
ledger. Each key and signature names its scheme by a tag, so a later scheme is a new tag; every
constant is a field of a config struct, with provisional values.

**The hash function.** The protocol uses `H` (currently BLAKE2s-256) for a transaction's hash, a key hash and an address, a
block's hash, the commitments to a block's transactions and releases, the digest of an authorization's bytes, and
the digest of an authorization list. The ledger re-exports `starknet_pq_primitives::LedgerHasher`. A lint rejects
BLAKE2s by name elsewhere (`disallowed-types` in `clippy.toml`), so replacing `H` is a new implementation behind
that name. Three hashes are not `H` and do not move with it: the internals of a signature scheme (SLH-BLAKE2s is
BLAKE2s by definition; a scheme is replaced by a new scheme tag), the SHA-256d of the Bitcoin-format proof of work,
and the proof system's own hash (the fold output of 8.1 and stwo's commitments), which a proof format fixes. The
leaf circuit rebuilds `H` for the key hash and the list digest (8.1), so a new `H` also needs a new circuit and
proof format. A replacement outputs 32 bytes. It changes every identifier, so it starts a new chain from a new
genesis; replacing `H` on a running chain is not designed.

What follows from these, and is assumed throughout: no aggregators on the network; no anchor, so a transaction expires
only when its nonce is used (a node still drops what it holds after a TTL); no Lag, Anchor or Uniqueness rules; no
skipped transactions and no record of charges. Every included transaction executes.

The default simulator workload uses the worker policies in item 34. It sends transfers, resubmits
the active policy to cancel queued payments and exercises delayed payments that cannot be
funded at release.

*Implementation status:* the crates (`starknet-pq-p2p`, `-net`, `-producer`, `-miner`, `-devnet`) implement this design, with
real signatures, on storage in memory or on disk (`starknet-pq-storage`: a RocksDB directory).
A wallet (the transaction simulator's, in `starknet-pq-tx-simulator`) is a non-pool peer that runs its own
node for the state and announces its transaction again until a block includes it. A wallet that runs no node
asks one over a JSON-RPC API outside the peer protocol (`starknet-pq-api`, on `spq-devnet` with `--api-listen`):
an account's record at the head, the head, a block (decoded, and when asked the
canonical bytes of its header, of its transactions' bodies and of its AuxPoW beside, so a client can check
them against the block's hash and its transactions' hashes itself, each the hash of those bytes, and check the
block's proof of work),
transaction status and submission of canonical transaction bytes. Transfers, policy changes and alerts
share the same submission method, served on a path of its own, one call per request and never in a
batch, so a load balancer can limit submissions per client apart from the reads.
The API decodes a submission and checks its body and price (4.4 step 2). It then verifies
the supplied signatures off the service loop, with at most two submissions verifying at
once by default. This includes retries and transactions the account cannot pay for.
An invalid signature costs no service-loop turn. A submission that passes goes to the
loop once. The node returns `pool` for an exact retry of a pooled transaction or
`included` for an already included body without checking signatures again. It can also
reuse a signed copy it holds for the same body and signer keys. Otherwise the node runs
its own admission checks (4.4). Reads take one turn of the loop.

The API and mining port each have their own listener and connection budget (`connection_server`).
The API serves at most 512 open connections by default, including idle ones and health checks.
This allows one HTTP/1.1 connection per concurrent request and as many idle connections.
Both share the same pool of slots.
It closes excess connections without an HTTP response. Both listeners wait 100 ms after an accept error
before trying again. At shutdown the API gives all active calls 30 seconds together to finish.

On HTTP/1.1 and HTTP/2 the API gives the first request head at most 30 seconds. A connection with no
active request closes after 30 seconds by default (`--api-idle-timeout-secs`). A write restarts that
wait, so a large response can keep going. The last request to finish or be cancelled starts a new wait.
The Kubernetes entrypoint sets the idle time to 620 seconds so the load balancer closes idle connections
first, after 600 seconds.

The API works on 256 JSON-RPC requests at once by default, counted together for all clients, and answers one beyond them
429. A request counts from its head to its answer, so its body has 15 seconds to arrive whole (`body_deadline`):
one that takes longer is answered 408 before any method is called, and over HTTP/1.1 its connection is closed (over HTTP/2, its stream alone).
The limit is short
so that an unfinished request holds its place briefly, and long enough for a transaction of the largest size, about
620 KB as hex, at about 330 kbit/s. The time a
method takes, such as a submission's wait for its signature check, is not limited. The API tells no client from
another: behind a load balancer every connection is the balancer's, so limits per client belong there.
Clients poll for blocks. For load balancers, `GET /health` requires a synced node at its best
stored head with at least one connected pool peer (§2.1). Direct RPC calls remain available
without peers.

The node still lacks a separate slot
class for wallet connections (1.2); discovery (section 1), so a
node dials only a configured list of addresses or names; a miner on real Bitcoin mining software: the miner
(`starknet-pq-miner`, item 24) works on a simulated Bitcoin mining job that commits to this chain alone, and an
AuxPoW as merged-mining software makes it is checked only against recorded blocks (one of Dogecoin and three of Namecoin, one of them with its work); a difficulty adjustment in the protocol crates (it is the devnet's:
6.3); a network configuration file. Of items 13 to 18,
as implemented, the wallet, which is not told which recipients have a
record, budgets for all of them being new.
Storage format 1 uses a single `storage_format` row in `chain_meta`. Its value is the four bytes
`SNPQ` followed by the version as a big-endian `u64`. Only an empty database can be initialized.
Opening an existing database requires an exact marker match. During development a change
to row encodings can keep version 1. The marker cannot detect such a change. Reading a
stored row that fails to decode aborts the node. Use a fresh data directory on every
affected node when row encodings change.

The proof and its prover are in
`prover/crates/starknet-pq-circuit-proofs`, on the nightly toolchain, and its verifier in
`crates/starknet-pq-proof-verifier`, on stable.

Contents:
1. Discovery
2. RPC and message handling
3. Header sync and gap filling
4. Node work per message
5. Transaction pool and storage
6. Block production
7. Open: reorgs, sync without a state root, chain proofs, block interval
8. Fast sync

---

## 1. Discovery

### 1.1 A node dials the addresses it is given and those it hears of

- A node dials the addresses or names its operator gives it (`--peer`), and accepts the peers that dial it, up to
  the inbound caps (1.4). It records the addresses its peers tell it and tells them to peers that ask (1.5), and
  dials them to fill the outbound slots its given peers leave free.
- **Dialing from the address book.** Each time it refills its dials (once a tick, and when its caller names a
  peer), after the dials of the peers it was given, a service has its book settle the addresses that wait
  for a tried slot ("Test before evict") and, with a free outbound slot, choose an address ("Selection",
  from either table), which it dials. A slot is free for the book only if no connection or dial holds it and no
  given peer waits for it: a given peer that was down waits to be dialed again without holding a slot, and
  the book's addresses leave it one. The service passes over an address, and asks the book for another, up to
  10 each time, if the address is in the network group of a peer it dialed or is dialing (as in Bitcoin
  Core, so that one network cannot hold every outbound slot), if a connection to it was tried in the last 10
  minutes (as Bitcoin Core does in its first 30 tries of 100; the book would choose it again, less often, and
  in a book of few addresses at every tick), or if a connection the node has or is dialing stands for one to
  it: on the internet any connection with the address's host, in either direction, as in Bitcoin Core, and on a
  private network only one with that same address, since several nodes may share a host. What a peer says of
  the node's address rules no address out: a peer can name any address, which would keep the node from dialing
  it. A node that dials its own address ends the connection at the handshake (2.1), which counts as a failed
  attempt. On a
  private network two nodes on one host that hear of each other may each dial the other, and hold two
  connections; nothing tells a node that a peer that dialed it listens at an address it hears of. A banned
  address is not dialed. The book learns how each dial ended: a peer the node dialed whose `Handshake` the
  node took is a connection that worked ("Address book"), for a given peer too if the book holds it; a dial
  that failed, or a dialed peer that left before its handshake, is a failed attempt. An address the book
  chose is not retried on the connection manager's ladder and not dialed again when its connection closes:
  the book chooses again.
- **Blocks-only connections.** Beside its 8 outbound slots, which carry blocks, transactions and addresses, a
  node has 2 for blocks alone, as Bitcoin Core does, so that these connections are hard to find by watching
  what a node gossips. A node first dials its anchors into them, the peers it had for blocks alone when it
  last stopped (1.5), whether or not a slot that carries everything is free; after those, only the address
  book fills them, by the rules above, once no slot that carries everything is free; no given peer waits for
  one of them, so one that waits keeps none from the book. On such a connection the node's `Handshake` has
  `relay_txs` not set, the node sends the
  peer no `TxAnnounce` and drops those the peer sends, sends it blocks as to a peer without a pool (2.1), asks
  it for no addresses, takes none it tells, answers no `GetAddr` of it, and forwards and announces none to it
  (1.5). Unlike Bitcoin Core, a node does not disconnect such a peer for sending a transaction announcement,
  and it still answers what the peer asks for, transactions of its pool included, which Bitcoin Core does
  not send such a peer. A given peer never takes such a slot. An address dialed for blocks alone that the
  node's caller then names as a peer keeps its connection as it is, and is dialed as a given peer, to carry
  everything, when that connection closes.
- **Feeler connections.** As in Bitcoin Core, a node with no free outbound slot of either kind opens a feeler
  connection about every 2 minutes (the waits are drawn as those between forwarded `Addr`s, 1.5), one at a
  time: a connection that tests an address and holds no outbound slot. The address is the occupant of a tried slot
  that another address waits for ("Test before evict"), if any waits, and otherwise one the book chooses from
  its new table; the same addresses are passed over as when dialing from the book, except that the network
  group of an outbound peer rules none out. An occupant the node has a connection with (not one it is still
  dialing) needs no test: each time the node refills its dials, with or without a free outbound slot, the book
  records a connection that worked for it, so that a peer the node has is not moved out of its slot untested.
  When the node takes the peer's `Handshake` the book records a connection that worked and the
  node closes the connection, having asked the peer for no addresses and started no sync with it, whatever
  work it claims; a feeler is no peer to the node's caller, which is told of neither its connection nor its
  end. A feeler that fails is a failed attempt. A node with a free outbound slot opens none: it fills the
  slot from the book, which tests an address as well. Unlike Bitcoin Core, a node does not wait a random time
  of up to a second before it dials a feeler.
- **A stale tip.** A node whose outbound peers all withhold blocks sees nothing of it but a tip that does not
  change. As in Bitcoin Core, a service checks its node's tip every 10 minutes: the tip is stale if it has been
  the same block for more than 3 block intervals and the node holds no header it checked (3.5 step 1) whose
  block it has not stored: one whose block is still to be fetched in a peer's sync, or one of an interval synced
  from proofs (8.5), whose blocks, fetched or not, are written once its proof verifies. A block that its sync's
  peer pruned (3.5 step 4) does not count: only another peer can give it. A sync that has only
  asked for headers or for an interval does not count: any peer starts one with the work its `Handshake`
  claims, which nothing has checked, and could put the check off with it. While the tip is stale, the node has
  one outbound slot that carries everything beyond its 8, filled as the others are: a given peer that waits
  takes it before an address of the book does. A check that finds the tip not stale takes the slot back. Every
  45 seconds, a node with more than its 8 outbound slots that carry everything held (by the peers whose
  `Handshake` it took, and by the given peers that wait to be dialed, whether for a first dial, for the time
  to retry or for the end of a ban) closes one connection: of those to
  addresses its book chose, the one that least recently sent a block the node
  connected, one that sent none before any that did, and of equals the one connected last. So the extra
  connection is the one closed unless it brought a block the others did not. A given peer that waits counts
  because the book leaves it a slot only while one is free: a connection the book made into the extra slot
  would otherwise hold the slot of a given peer that was down, which would not be dialed again once the extra
  slot is taken back. For the same reason a peer given while the book's connections hold every slot gets one
  of them. A connection less than 30 seconds
  old, or one a sync is under way on (of headers, of blocks, or of an interval from proofs, 8.5), is kept and
  looked at again 45 seconds later. Once a connection is closed
  the slot is taken back until the next check finds the tip stale, so a stale tip costs the network one
  connection per check. No connection to a given peer is closed for it, so a node given more peers than it has
  slots keeps the one that took the extra slot. Where Bitcoin Core compares the times peers last announced a
  block it did not have, a node compares the times they last sent a block it connected. Not built: Bitcoin
  Core's extra connection for blocks alone every 5 minutes, and its closing of an outbound peer whose chain
  stays behind the node's.
- **Seeds.** A node may be given seeds (`--dns-seed`): `host:port` names, each of which the DNS answers with
  addresses of nodes of the network, at the name's port, or `ip:port` addresses, which stand for themselves. They are what a node with an empty address book
  starts from, whether or not it is given peers. The rules are those of Bitcoin Core's DNS seeds. A node whose book is
  empty asks at once; one whose book holds an address first waits 11 seconds (5 minutes if the book held
  1,000 addresses or more when it started) and asks only if it then has fewer than 2 outbound peers at addresses
  of its book whose `Handshake` it took, a peer it was given or one for blocks alone not counted; with 2, it asks no seed again
  until it restarts. It asks 3 seeds at a time, in the order given from one chosen at random, and the next 3
  only once those have answered and, if the book then holds an address, the wait has passed again with fewer
  than 2 such peers. Of one seed's answer it takes at most 32 addresses. Each goes in the book, if the address
  policy takes it, as last seen 3 to 7 days ago (a seed says nothing of when, and an address a peer saw lately
  is the better guess) and as reported by the first address of the answer, so that one seed fills no more
  of the new table than one peer can (Bitcoin Core derives the source from the seed's name). The book's
  addresses are then dialed as any others; a seed is not dialed for being named, and is trusted no further
  than a peer that reports addresses. A lookup has 30 seconds; a seed that does not resolve is not asked again
  until a restart, so a node whose seeds all fail while its book is empty stays without addresses until then. `seeder/` holds a
  program for a seed's operator, which crawls a network and answers the seed's name with nodes it found
  reachable; it is no part of a node, and its design is `docs/agents/DNS_SEEDER_DESIGN.md`. Not built: Bitcoin
  Core's addresses compiled into the binary (fixed seeds); and a connection to a seed node that only fetches addresses
  (`-seednode`).
- **Reference for the connection manager:** reth's peer manager (`reth-network`, `PeersConfig`: slot refill,
  backoff, bans, persisted peers, reputation). MIT/Apache, but tied to reth types, so we copy the design
  rather than depend on it.
- (A departure. The repository held Ethereum's Discovery v5, adapted from reth and never started, and no longer
  does. Discovery v5 gives every node a record signed with a secp256k1 key, a classical identity that nothing
  else in a node needs. A post-quantum signature cannot take its place: a record holds 300 bytes, and an SLH-DSA
  signature is 7,856 B at the 128s parameters.)
- **The address book** (`starknet-pq-discovery`), after Bitcoin Core 28.0's address manager. A node uses its
  addresses, its policies, adding a reported address, the addresses to share, the peers to forward to (1.5),
  choosing an address to dial or to test and recording how a dial ended.
    - *Address.* An IP address and a TCP port, encoded as a tag (1: IPv4, 2: IPv6), the IP's bytes and the port.
      An IPv4-mapped IPv6 address is the IPv4 address and has no encoding of its own. One module knows what an
      address is made of, so another format replaces it there.
    - *Group.* Addresses one party is likely to control: an IPv4 /16, an IPv6 /32, a /36 within
      `2001:470::/32`, and one group for every address the internet does not route.
    - *Address policy.* A network on the internet takes the addresses the internet routes and groups them by
      range. A private network (a devnet on one machine or in one cluster) takes every address that can be
      dialed, each a group of its own. A connection stands for one to an address, which is then not dialed,
      if on the internet the two are of one host and on a private network they are the same address.
    - *Address book.* A new table (1,024 buckets) of addresses heard of and a tried table (256 buckets) of
      addresses connected to, of 64 slots a bucket. A hash keyed with a secret of the node places an address:
      one source group reaches 64 new buckets and one group 8 tried buckets. An address heard from several
      sources is in up to 8 new buckets. An address not seen for 30 days, or that failed 3 attempts without
      ever answering, or 10 with its last answer over a week old, gives its slot to another.
    - *Selection.* A table (either with equal chance), a bucket among those that hold an address, then an
      address, accepted by a chance that a try in the last 10 minutes divides by 100 and each failed attempt, up
      to 8, multiplies by 0.66. Each address passed over raises the chance of the next by a fifth, so a book of
      unlikely addresses still gives one, after a bounded number of tries.
    - *Test before evict.* An address that answers and whose tried slot is taken waits, with at most 9 others,
      for the node to dial the occupant. The occupant keeps the slot if it answered in the last 4 hours. If a
      try of it failed since the address's own last answer and counted against it, the address takes the slot;
      a try the node gave up on for its own reasons is no test, and neither is a failed one from before that
      answer, which may be the first of a time the node was offline. (Bitcoin Core takes any try of the last 4
      hours that got no answer as the test.) If it was not tested, the address takes the slot untested once its own last answer is
      over 40 minutes old.
    - *Stored form.* The book encodes to bytes and decodes from them, for a node to keep it over a restart;
      a node stores it in a file (1.5). The bytes begin with the key, so they are as secret as it; then come the
      time an address last answered, the addresses in ascending order, each with its first source, its times,
      its counted attempts and its table (for the new table its slots, ascending), and the addresses that wait
      for a tried slot. Decoding refuses what no book of the same policy encodes to: an address the policy
      refuses, a tried address that never answered or whose slot another holds, a new slot that is not the
      one the key gives the address in its bucket, more than 2^31 counted attempts, times and counts that do
      not agree (an address that answered but was never tried). Which buckets of the new table an address is
      in is not checked: each depends on the peer that reported the address when it took that slot, and the
      book keeps only the first.
    - *Addresses to share.* What a node is to tell a peer that asks for addresses: a uniformly random choice
      among the addresses of both tables, without those that would give their slot to another, each with the
      time it was last seen (the address's encoding, then the time as a `u64`). At most the number the caller
      asks for, and on the internet at most 23% of the book's addresses, rounded down, so that no one request
      reads the book; a book of fewer than 5 addresses shares none. A private network shares up to all of
      its addresses, where Bitcoin Core has one rule: such a network has too few for a share of them to be any.
    - *Peers to forward to.* Which of a node's peers an address it hears of is forwarded to (Core's
      `RelayAddress`): the 2 that the book's key ranks highest for the address, by a hash of the key, the
      address, the day and the peer's number, or all of them if they are no more. The ranks hold for a day,
      which for each address starts at a second of the day that the key gives it, so a node that hears of an
      address many times in a day tells the same peers while the peers it chooses among are the same (the
      peer that told it is not among them). No peers for an address the policy refuses.

### 1.2 What is ours

| Item | What |
|---|---|
| Connection manager (small) | Keep ~8 outbound connections to the addresses given + an inbound cap; backoff after reth's design |
| No node identity | A node has no node key and no node ID. A connection is encrypted, with new keys each time, and not authenticated (1.3, 1.4) |
| Bans | The node's policy, not a protocol rule (4.8): a bad-point score per IP, halved every minute; never for relaying a block that turns out invalid |

A node asks the seeds it is given (1.1). Their operators keep the records by hand or run the DNS seeder in
`seeder/`, which no node depends on. The address book and the `GetAddr`/`Addr` messages are Bitcoin's design
(1.1, 1.5).

**Departure: no session authentication.** The earlier plan had each side sign the TLS session with a hybrid of SLH-DSA
and a classical signature. The peer protocol does not, and the signature is no longer planned. A node publishes nothing
that such a signature could be checked against, and without an identity it has nothing to prove, as in Bitcoin. Nothing
long-lived means no key to steal and no signature for a quantum computer to forge.

Open:

- Transport: **decided: one TCP connection per peer**, its messages written whole in the order queued, with a
  limit on what a node queues to a peer (1.4).
- Post-quantum scope of the network: 1.3, "Status".
- Inbound cap: **decided: `max_inbound` connections in all and `max_inbound_per_ip` from one IP, and a full node
  closes one inbound connection for a new one** (1.4).
- **Wallet connections.** A wallet is a full peer today: the preamble and the key exchange (1.4), then a
  `Handshake` with head and work. Each wallet takes an inbound slot, so many
  wallets (or one party posing as many) can fill the slots that producers need: a DoS risk, and an eclipse
  risk against the inbound cap. To decide: a separate slot class for peers with
  `relay_txs` not set (its own cap, evicted first, no header sync served beyond what they ask), or a separate
  submission endpoint outside the peer protocol. The second exists: the JSON-RPC API (`starknet-pq-api`),
  whose clients are not peers and take no slot. Still open: whether the peers without a pool that remain
  (explorers, observers, a wallet that runs its own node) get a slot class of their own.
- What a ban is keyed by: **decided: the IP** (4.8), since a node has no identity. That hits everyone behind a
  carrier-grade NAT, and is cheap to dodge with many addresses.

### 1.3 Disclaimer: post-quantum networking

- **Of the network layer, only the key exchange is in the post-quantum scope so far.** The rest of that scope is
  proofs, consensus, signatures, accounts and the hash function.
- **Safety doesn't depend on the network.** Everything relayed is checked by the receiver: block headers by PoW, transactions by their signatures, nonces and balances by the node's own execution.
  A peer can't make a node accept anything false, and all relayed data is public.
- **What is post-quantum:** the key exchange of every peer connection, hybrid `X25519MLKEM768` (rustls with
  aws-lc-rs, 1.4). A session stays secret while either X25519 or ML-KEM-768 holds, so what is recorded today does
  not open to a quantum computer later.
- **What the encryption is for.** It hides from whoever sees the traffic which address a transaction first came
  from, and it makes tampering cost a full active attack on each connection.
- **What the encryption does not do.** It stops a passive eavesdropper, and not an active one in the middle: a node
  has no identity and no peer is authenticated (1.2), so someone who sits on the path can exchange keys with
  each side and read, change or drop what passes. An eavesdropper still sees the preamble, which names the network,
  and, from the connection itself, the two addresses and the sizes and times of what is sent.
- **Worst case for an attacker on the network:** surround a node (eclipse), i.e. a
  **liveness** attack: delay or hide blocks. **Not** forging blocks or transactions, or stealing funds.
- **Status:** accepted for testnet. Before mainnet, decide whether the rest of the P2P layer stays out of the
  post-quantum scope.

### 1.4 Transport: one connection per peer

**On the wire.**

- The dialer opens one TCP connection and sends the preamble: the magic `SNPQ` and its 32-byte chain ID, 36 bytes
  in total, in the clear. Another network or another protocol closes the connection without a reply, before the
  acceptor makes any key.
- The two then exchange keys: a TLS 1.3 handshake, the dialer as the client, with `X25519MLKEM768` as the
  only key exchange and `TLS_AES_256_GCM_SHA384` as the only cipher suite. A peer that does not offer both, or
  that sends its messages in the clear, is refused; there is no plain connection to fall back to. Each connection
  makes its keys anew: no resumption, no tickets, no early data.
- TLS has the acceptor sign the handshake. It signs with an Ed25519 key it makes for that one connection, sent as a raw
  public key (RFC 7250), without a certificate. The dialer checks the signature and takes any key, so the key says
  nothing about the node and authenticates nobody (1.3).
- Both ends derive one *session value* from the session: 16 bytes of the TLS exporter (RFC 8446, section 7.5) under the label
  `EXPORTER-starknet-l1-session-value`, with no context. The producer's process logs it in `peer connected`
  (`docs/DEVNET.md`). Two operators who want to be sure of a link between their nodes compare it by hand: someone in
  the middle has a session with each, and those have different values. The nodes do nothing with it.
- The acceptor allows 5 s for the preamble and the key exchange together (`accept_timeout`), and the dialer 5 s for the
  connection, the preamble and the key exchange (`dial_timeout`). TLS refuses a handshake message over 64 KiB. A key
  exchange costs the acceptor about 0.2 ms of CPU (measured on localhost, a release build), and a peer that connects
  again and again can ask for one each time: the inbound caps limit those in progress, not their rate.
- A dial succeeds once the key exchange has: a dial to a node of another network, to one that refuses the connection, or
  to one that does not encrypt, fails.
- After the key exchange, in both directions and encrypted, each frame contains a little-endian `u32` length followed by
  one encoded message. The writer sends whole frames in queue order. If the length exceeds `MAX_MESSAGE_BYTES` (40 MiB), the
  reader closes the connection without reading the payload. Otherwise it grows the buffer as bytes arrive, so a peer
  does not make a node hold more than it has sent, and decodes the complete payload. A decoding error also closes the
  connection.
- The class of a message is `Message::channel()`: *bulk* for the replies that carry transactions, transaction
  lists and proofs, *control* for the rest. It is not on the wire and not a priority: it says how the receiver
  treats the message ("Reading").

**Writing.** One writer task per peer writes one queue, first in, first out. It flushes each message to the kernel
before it counts it as written and takes the next: TLS buffers up to 64 KiB, which would otherwise keep the end of a
message, uncounted, until something else is sent. So TLS holds no bytes but those of the message being written. A
message therefore waits for the bytes
queued before it, so the node bounds them: while 1 MiB or more (`SEND_QUEUE_BUSY_BYTES`), or 64 messages or more, are
queued to a peer and not yet written, the peer's send queue is *busy*, and the node does not handle that peer's next
request ("Reading"). The requests a peer sent wait as requests, which are small, and not as replies. A megabyte is
80 ms at 100 Mbit/s and 0.8 s at 10 Mbit/s; Bitcoin Core stops at the same size. Three things the limit does not do:

- It is a threshold, not a size limit. A reply of any size is queued when the queue is under it, and then nothing
  more is answered until the peer has read the queue down. So a message can wait for 1 MiB and one whole reply, and
  a reply can be large: up to `MAX_MESSAGE_BYTES` at the protocol's worst. Nothing interrupts a message once begun.
- It holds back the peer's requests, not the node's own messages. Announcements and the node's
  requests are queued whatever the load, and the queue takes 256 messages in all; a peer whose queue is full is
  dropped as stalled.
- It bounds memory too: without it a peer that asks for much and reads slowly makes the node hold every reply.

**The kernel's send queue.** The kernel's socket buffer is a second queue ahead of a message, first in, first out, and
Linux lets it grow to megabytes on a busy connection. Both ends therefore set `TCP_NOTSENT_LOWAT` to 16 KiB
(`SEND_QUEUE_LOW_WATER`), which limits the data the kernel holds *unsent*; it does not limit the data in flight, so
throughput is not affected. With it, the node's limit is the one that counts. On a system without the option (the
code sets it on Linux only) a message can wait behind a socket buffer of data as well.

**Reading.** A reader task per peer reads the messages. A bulk message is a reply, and goes straight to the service
loop. The reader reads nothing more from the peer until the loop has handled it: one bulk message of a peer at a time.
A control message goes to the peer's *gate* task, which passes the peer's control messages to the service loop
in order and one at a time: the next goes once the loop has handled the one before and queued what the node sends
in answer, and the peer's send queue is not busy (2.0, "Replies wait for the peer to read"). One at a time is what
makes the limit hold: the reply to a request is counted before the next request is looked at. The reader never
waits for the send queue. That matters because the connection is shared: our reader must keep reading the peer's
replies to us while our own send queue to it is busy, or two nodes that each waited for the other's replies would
stop. What waits for the gate is bounded: at most 4,096 control messages or 8 MiB of frames (a single message may
exceed the bytes when it is alone), and a peer further ahead than that is disconnected. An honest peer's requests
are a few hundred of about a kilobyte each (`max_sync_txs_per_pass` at 32 hashes a request).

**The end of a connection.** A connection ends when its reader meets the end of the stream or an error, or its writer
fails a write. Either tells the gate, and the gate reports the end to the service loop after the control messages
read before it, so a peer that sends a message and closes has the message handled. Two limits keep a peer that is
gone from being served:

- Once the connection has ended, the gate does not wait for a busy send queue, which a peer that is gone does not
  read down: it reports the end in place of the message that would wait, and the messages behind it are dropped.
- After a failed write, what was queued is not written and no longer counts; what the node queues to that peer from
  then on is counted and dropped. So the node answers at most a queue's worth of the requests it had already read,
  1 MiB or 64 messages, before the end is reported. A message queued to a peer whose writer has ended is not a
  stalled queue.

**Pings.** The transport keeps a connection alive and finds a dead one, as Bitcoin does. Once a peer's handshake
is done, the service sends it `Ping(nonce)`, with a random 64-bit `nonce`, every `ping_interval` (2 minutes), and
answers a peer's `Ping(nonce)` with `Pong(nonce)`. A `Pong` with the number of the `Ping` in flight answers it; one
with another number answers nothing. No second `Ping` is sent while one is in flight, and a peer that leaves one
unanswered for `ping_timeout` (20 minutes) is dropped. The node itself takes no `Ping` or `Pong` from a peer whose
handshake is done; from another, a `Ping` or `Pong` reaches the node as a message that came before the peer's
`Handshake`, and the node disconnects the peer. Of the times a peer took to answer its `Ping`s
the service keeps the shortest, which is one of the things that keep an inbound connection from being closed for a
new one (below).

**Addresses.** The transport also asks for addresses and answers (1.5).

**Accepting.** A connection is let in or refused when it is accepted, before a byte is read from it: not an
IP that is banned, at most `max_inbound` (32) connections in all, at most `max_inbound_per_ip` (10) from one IP, and no
limit per IP for a loopback address, so a development network on one machine is not held to it. An accepted connection
holds its place from then until it closes, whether or not it completes its preamble and key exchange,
so the tasks that wait on strangers are at most the cap. A connection that fails either frees the place at once; it is not scored, since there is no
peer yet (4.8).

**A full node takes a new connection by closing another.** When `max_inbound` alone refuses a connection, the node
closes one inbound connection for it, chosen as Bitcoin Core's `SelectNodeToEvict` does, so that whoever fills the
slots first cannot shut the node off from honest peers. The inbound connections, those whose preamble or key exchange is awaited
included, are the candidates. The node protects, in this order: the 4 whose network groups a secret hash places highest
(the address book's key, 1.1), so no peer knows which groups are safe; the 8 that answered a `Ping` fastest; the 4 that
last sent a transaction the node took into its pool; up to 8 peers that asked for no transactions, by the last block
they sent that the node connected; the 4 that last sent such a block; and half of what is left, the longest
connected. Each step but the one for peers that asked for no transactions protects its full number, as Bitcoin
Core's does: where fewer peers answered a `Ping`, or sent a transaction or a block, the places left go to peers that
did not: for transactions first to peers that asked for them, and among those the longest connected, and for
blocks to the longest connected. A connection is as old as when the node accepted it. Of the rest it closes the youngest connection of
the network group that has the most, and of groups with
as many the one with the youngest connection. If nothing is left, the new connection is refused. With 20 inbound
connections or fewer every one is protected, so a cap below 21 never closes one. A connection closed this way is
not scored, and its end dials no address again but one the node was given; the address book may still choose its
address later, as any other. Unlike Bitcoin Core, no part of the longest connected is kept for peers of a kind of
network (Tor, I2P, localhost): the network runs over IP alone, and a connection from the node's own machine is
given no place of its own. The node reads its own counts of
transactions pooled and blocks connected before and after each message a peer sends, and a rise is recorded as
something new that peer brought.

The manager refuses an inbound connection if the same remote IP and port already have a live
connection or a dial in progress. An accepted inbound connection removes a queued dial only
for that exact address. A different source port leaves the configured endpoint alone. When
the inbound connection closes, the manager retries its address if still configured, after
the static retry interval (five seconds by default) and any ban.

**Open: priority between messages.** A message waits for everything queued to the peer before it; no kind goes ahead of
another. Bitcoin Core and the execution layer of Ethereum do the same on their one connection. So a block announcement
can wait for 1 MiB, one whole reply and the node's own messages queued before it ("Writing"). With a reply of 1 MiB, the
first two alone take about 170 ms at 100 Mbit/s and 1.7 s at 10 Mbit/s. The waits on a stressed network are not measured
yet; the metric `spq_message_send_wait_seconds` (`docs/DEVNET.md`) counts them. If half or more of the `BlockAnnounce`
waits there pass 100 ms, give block announcements a queue of their own, which the writer empties first: one then waits
for the message being written, not for the queue, and the wire format does not change. Cutting messages into small
frames and writing the control frames first would shorten the wait further, but changes the wire format. Measured on a
model of a bottleneck link kept full of 1 MiB replies to the same peer (real TCP sockets, 10 ms one way, a 256 KiB
first-in first-out queue, no packet loss), the median delay of a block announcement was 33.5 ms at 100 Mbit/s and 239 ms
at 10 Mbit/s with 16 KiB frames and priority, against 12.8 ms with no load.

### 1.5 Address gossip: `GetAddr` and `Addr`

The service that runs a node on its sockets (`starknet-pq-net`) holds the node's address book (1.1) and
exchanges addresses with peers whose handshake is done, by Bitcoin Core's rules. The node itself takes neither
message from such a peer; from a peer whose handshake is not done, either is a message before the handshake, and
the node disconnects the peer.

- **Messages.** `GetAddr` is its tag alone. `Addr` is a list of at most 1,000 addresses, each with the time it
  was last seen (1.1, "Addresses to share"); a longer list does not decode, which is scored as any message
  that does not (4.8).
- **Asking.** A node sends one `GetAddr` to each peer it dials, but for blocks alone (1.1), once the peer's
  handshake is done. It asks no
  peer that dialed it: such a peer may be there to fill the node's book.
- **Answering.** A node answers the first `GetAddr` of a peer that dialed it with one `Addr` of the addresses to
  share, at most 1,000, which may be none. It answers no later `GetAddr` on that connection, so that a peer
  does not read the book through many requests, and none from a peer it dialed, which could tell the node
  addresses of its own making and know the node again by them in an answer. An unanswered `GetAddr` costs the
  peer nothing. On the internet the answer is kept, as Bitcoin Core keeps its `addr` response: every peer that
  asks within 21 hours of the choice, and a time under 6 hours chosen at random with it, is told the same
  addresses with the same last-seen times, and the next to ask has a new choice made. A peer that connects
  again and again so reads one answer and not the book, a share at a time, and does not tell from last-seen
  times that change which addresses the node is connected to. Unlike Core, a node keeps no empty answer: it
  tells nothing of the book, and a node asked before its book could share an address would tell none for a
  day. The answer is held in memory, so a restart ends it. A private network keeps no answer (1.1, "Addresses
  to share"): each peer is told of the book as it is.
- **Recording.** Every address of an `Addr` the node takes is reported to the book with the peer as its source
  and aged by 2 hours, so that a relayed address never looks fresher than one heard of directly; the peer's own
  address, the one the connection is with, is not aged. The node takes
  as many addresses of a message, the first ones, as the peer's allowance (none from a peer it dialed for
  blocks alone, 1.1): 1 when the peer connects, 1,000 more
  when the node sends it `GetAddr`, and 1 more every 10 seconds while it is under 1,000. The rest are dropped
  and cost the peer nothing.
- **Forwarding.** An address a node takes is news, which it forwards, if it was last seen less than 10 minutes
  ago or no more than 10 minutes ahead, and came in an `Addr` of at most 10 addresses that is no answer to the
  node's `GetAddr`: after its question a node takes every `Addr` of the peer for the answer up to and including
  the first of fewer than 1,000 addresses. News goes to the peers the book chooses (1.1, "Peers to forward
  to") among the other peers whose handshake is done and that are forwarded addresses: every peer the node
  dialed, but for blocks alone (1.1), and a peer that dialed it once that peer has sent a `GetAddr` or an
  `Addr`. An address is forwarded
  with the time it was told with, and never to a peer that knows it: one that told the node the address, in
  an `Addr` the node took it from or not, or
  that the node told it in an answer or an earlier `Addr`, among the last 5,000 such addresses of that peer.
  Forwarded addresses wait in a queue of at most 1,000 for each peer, each in it once, where one more takes
  the place of a random one, and go in one `Addr` at a time the node draws for that peer: the wait from one to the next is
  close to exponential with a mean near 30 seconds (`address_forward_interval`; computed without floating
  point, which makes the mean 4% longer), so that when an address leaves a node
  says little of when it arrived.
- **Announcing itself.** A node that listens announces its own address to each peer that is forwarded
  addresses: once as soon as it is, and then after waits drawn the same way with a mean near 24 hours
  (`self_announcement_interval`). The announcement is the address, last seen now, queued with the addresses
  forwarded to that peer, and so it goes in the peer's next `Addr` unless the peer knows it or a later
  address takes its place in a full queue; an address queued already keeps its place with the later time. The
  peer forwards it as it does any news, so not when it comes as part of the answer the peer awaits to its
  `GetAddr` or among more than 10 addresses: it then hears it again at the next announcement. From its second
  announcement to a peer on, the node first forgets which addresses that peer knows, as Bitcoin Core does,
  so that the peer is told again what it may have dropped. The node's own address for a peer is the one
  that peer's `Handshake` said it sees the node at (2.1): as it is for a peer that dialed the node, which
  sees the address it dialed, and at the port the node listens at for a peer the node dialed, which sees
  the port the node dialed from; the node has none for such a peer that sees it at an IP of the other
  version than the one it listens at, or at an IP other than a loopback one when it listens on a loopback
  address alone. A node tells that address to no other peer, and announces none to a peer
  whose address for it the node's policy refuses. Unlike Bitcoin Core, a node has no address of its own
  but those its peers tell it, it announces itself while it still syncs, and it does not forget what a
  peer knows when it has no address to announce to it.
- **Policy.** A service keeps the addresses the internet routes unless its caller sets the private network's
  policy (1.1). The devnet's runner does not set it unless told to, so the nodes of a devnet whose addresses the internet
  does not route (one machine, one cluster) record no address, tell none and dial none but those they are
  given: discovery is off there. Nodes at addresses the internet routes exchange them and dial them.
  To test discovery on such a devnet, its nodes are started with `--address-policy private`, which sets the
  private network's policy, and `--address-forward-secs`, `--self-announcement-secs` and `--feeler-secs`
  shorten those three waits. A node takes none of the four flags without `--devnet`.
- **Stored.** A node given a file for its book (a devnet node with a data directory: `address_book` in it)
  reads the book from it when it starts, writes it every 15 minutes, as Bitcoin Core does, and when its
  service is stopped, in the book's stored form (1.1). The file holds the book's key: on Unix only its owner
  reads and writes it. It is written under a temporary name beside it and renamed, so a node that dies
  halfway leaves the file of before. A node does not start on a file it cannot decode: its operator moves
  the file away, as with Bitcoin Core's `peers.dat`. The file names neither its network nor its address
  policy: a book stored under another policy is decoded under the node's, and refused only if it is no
  book under that one (an address the policy refuses, two tried addresses in one slot). Without a file, the
  book starts empty with a new key every time a node starts. A node killed without its service being
  stopped loses what it heard since the last write.
- **Anchors.** A node given a file for them (a devnet node with a data directory: `anchors` in it) writes
  to it, when its service is stopped, the addresses of the peers it dialed for blocks alone and whose
  handshake it took, at most 2, as a `u32` count and the addresses; one its caller has since named as a
  peer is left out, since the node dials that one to carry everything. When it starts it reads the file and
  removes it, as Bitcoin Core does `anchors.dat`, so a node that cannot stay up on its anchors does not dial
  them at every start; with no such peer when it stops, it writes no file. It then dials an anchor into each
  free slot for blocks alone before any address of its book, under the rules of a dial from the book (1.1),
  but whenever the anchor was last tried: a node that starts again soon after it connected still dials it.
  A book filled with an attacker's addresses while the node was down so does not decide all its first
  connections. An anchor is dropped once dialed or refused. A node does not start on a file it cannot
  decode.

---

## 2. RPC and message handling

What a node **sends** when it receives each message. The local work in between (signature verification, pool,
validation, execution) is section 4.

### 2.0 RPC

**Discovery side**: none (section 1).

**Connection side**, ours, on our transport (one TCP connection, 1.4), once per peer:

- `Handshake(version, chain_id, relay_txs, head, work, nonce, observed_address)`:
  - `version`: the version of the peer protocol the node speaks, 1 today. It tells which upgrades the node knows
    (item 38). A peer older than the next block's upgrade needs is disconnected (2.1); a newer one is accepted.
  - `chain_id`: the same 32-byte chain ID as the preamble. A mismatch → disconnect.
  - `relay_txs`: whether the node wants transaction announcements, as the `relay` flag of Bitcoin's `version`
    message. It is not a permission: **any peer may send transactions to any node**, whatever its own flag.
    - Set (a **pool peer**): the node keeps a transaction pool: producers and relays. We send it `TxAnnounce`.
    - Not set (a **non-pool peer**): wallets, explorers, observers. We send it no transaction announcements.
    - Blocks and headers go to both alike, right after the cheap checks of the header and the list (4.5
      step 6).
    - A node that keeps a pool still leaves it not set on a connection it opened for blocks alone (1.1).
    - Whether a node *produces blocks* doesn't matter to its peers, so it isn't in the handshake.
  - `head`: hash of the peer's best block.
  - `work`: the peer's **total accumulated proof of work** up to its head, i.e. the sum over its chain of the expected
    number of hash attempts per block (from each block's difficulty target). A 256-bit number, as Bitcoin's
    chain work is (decided 2026-12-09): a block of target `t` in full adds `2^256 / (t + 1)`, rounded down,
    computed as Bitcoin does. On the wire and in the store it is 32 bytes, little-endian. The sum is exact and
    is never capped: a block of the hardest target a header holds, 2^64 (6.1), is below 2^192 hashes, so
    the work of a chain of fewer than 2^64 blocks is below 2^256.
    - Fork choice is by most work, not by height. A long chain of low-difficulty blocks has more height but
      less work, so height can be faked cheaply and work can't.
    - It tells us whether this peer has a better chain than ours, and so whether to sync from it. The claim is
      unverified until we download and check the headers.

**Producing side**, ours:

| RPC | Response | Use |
|---|---|---|
| `TxAnnounce(List[tx_hash])` | (none) | transaction relay; any peer may send it, and it is sent only to pool peers |
| `GetTxs(List[tx_hash])` | `Txs(List[tx])` + `NotFound(List[tx_hash])` for the ones not held | fetching announced transactions, any copy of each |
| `GetListedTxs(List[tx_entry])` | `Txs(List[tx])` + `NotFound(List[tx_hash])` for the entries whose copy is not held | fetching the transactions of a block: each entry names the copy the block lists, signed by its keys (item 35) |
| `GetBodies(List[tx_hash])` | `Bodies(List[body])` + `NotFound(List[tx_hash])` for the ones not held | the bodies of transactions, without their authorizations: any node serves them, and a node asks for them when it syncs an interval from proofs (8.5, 8.7) |
| `GetProvenRanges(after)` | `ProvenRanges`: the ranges of the replier's proven chain that start after `after`, up to the end of its chain proof, each as its last block, and that proof; the first of those ranges without the proof, where one reply does not hold them all; or nothing | fast sync (8.5): every node serves it; a node with a verifier sends it once it is synced, and one that is behind, with its proven chain ending at its head, sends it when a peer's handshake claims more work |
| `GetRangeDigests(after)` | `RangeDigests`: the 32-byte digest of each of those ranges, and that proof; or nothing | fast sync (8.5): every node serves it; a node sends it to a peer whose ranges came without a proof, when it holds no verified proof of that peer's that covers them |
| `Ping(nonce)` | `Pong(nonce)` | the transport's check that a peer is still there (1.4) |
| `GetAddr` | `Addr(List[(address, last_seen)])`, or nothing | addresses of other nodes (1.5); an `Addr` is also sent unasked, with news a node forwards |
| `BlockAnnounce(header, aux_pow, List[tx_entry])` | (none) | a block is relayed as its header, its AuxPoW (6.1) and its transaction list, not the full block |
| `HeaderAnnounce(header, aux_pow)` | (none) | a header relayed without its block's transaction list: the sender does not fetch that block, since its chain has less work than the sender's or the sender lacks the blocks under it (2.5 step 6) |
| `GetHeaders(locator, stop_hash?)` | `Headers(List[(header, aux_pow)])` | unknown parent, sync (section 3) |
| `GetBlockTxHashes(List[block_hash])` | `BlockTxHashes(List[(block_hash, List[tx_entry])])` + `NotFound(List[block_hash])` | the transaction list of a block known only by its header (section 3) |

- `tx_entry` starts with the 32-byte transaction hash (`tx_hash`), then the sender list and the guardian list.
  One-byte counts allow 0–12 sender keys and 0–6 guardian keys. A key takes one scheme byte and
  32 public-key bytes. Keys increase strictly within a role by scheme tag and then key bytes.
  A key shared by both roles appears in both lists. Entries occupy 34 to 628 bytes.
- `tx` consists of the signed body followed by the sender authorization list and the guardian
  authorization list. The two one-byte counts have the same bounds as in `tx_entry`. Each entry holds
  the scheme tag, the full public key and a signature over `tx_hash`. The keys in these two lists,
  in the same order, must match the block's `tx_entry`.
- The body encodes the version, flags, sender, nonce, `price`, action and optional metadata
  (item 36), in that order. The flags byte must be zero.
  A transfer (tag 0) carries a one-byte triplet index, a little-endian
  `u16` `token_id` and the counted payments. Only token ID 0 (STRK) decodes.
  A policy change (tag 1) carries a one-byte triplet index, one `stop_actions` byte that is
  0 or 1, and a complete proposed policy.
  The index selects a row of the corresponding list in the sender's policy in force. That row
  specifies the exact owner count, whether the guardian must sign and the base delay. An alert
  (tag 2) carries just the level. It requires the sender's watcher threshold and an empty guardian
  list. See [the account design](ACCOUNT_TX_DESIGN.md#signatures-under-an-account-policy).
- Inclusion charges the sender `gas × price` and credits the entire fee to the reward address (6.4).
- `tx_hash` hashes the chain ID (ASCII padded on the right with zeros to 32 bytes) followed by the encoded body under
  `SNPQ/TX/v0`. The node supplies its chain ID locally. The authorization lists are
  outside this hash. The block commits to the signer keys through `tx_entry`, leaving the
  signature bytes outside the commitment.
- The header commits to the ordered list of `tx_entry` by a simple Merkle root (6.1).
- `locator` = Bitcoin's block locator; see section 3.
- **Anyone can send a transaction.** A wallet connects like any other peer (with `relay_txs` not set) and sends
  `TxAnnounce`; the node fetches the transaction with `GetTxs` as from any peer. There is no separate submission
  protocol and no list of who may send. This is how Bitcoin works: any peer may send `inv` / `tx`, and a node
  accepts a transaction on its own checks, not on who sent it. What limits abuse is the check against the state,
  made before the authorization is verified, and the node's policy: rate limits, and a ban for an invalid
  authorization (2.2).
- **One message for many hashes.** The rules below announce and request transactions one `tx_hash` at a time. Hashes that one
  event announces to a peer, or asks of it, one after the other go in one `TxAnnounce`, `GetTxs` or `GetListedTxs`, up
  to 1,024, 32 and 32 a message. A control message of another kind to the peer in between starts a new one, so the
  messages keep the order the rules give them. A node sends a peer's messages through a queue of bounded length and
  drops a peer whose queue is full, so one message per transaction drops peers whenever an event touches many
  transactions: a reply that brings a block's transactions into the pool (2.2 step 4), as every reply does for a node
  that catches up, or a peer that goes away with many requests in flight (2.2 step 7).
- **Replies wait for the peer to read.** The bulk messages a node sends a peer are all replies to requests the peer
  sent, one reply a request. A node handles a peer's control messages one at a time, and the next only while less
  than 1 MiB and fewer than 64 messages are queued to that peer and not yet written (1.4, "Writing"), whatever the
  message. So a peer that asks for more than that, as a sync's pass does (3.5), is served as fast as it reads and
  never dropped for it: its requests wait in order in a bounded backlog (1.4, "Reading"), and while the queue is
  busy the peer's other control messages wait behind them too. The peer's bulk messages, its replies to us, are
  passed on without such a wait, and the connection's reader never waits for the send queue, since two nodes that
  each waited for the other's replies would stop. A peer whose backlog passes its limit is disconnected. The node's
  own messages to a peer are queued whatever the load, up to 256 messages in the queue; a peer whose queue is full
  is dropped.
- Open: short transaction IDs in `BlockAnnounce` (Bitcoin's BIP 152).

### 2.1 Received `Handshake`

A node sends its `Handshake` as soon as a connection is up, whichever side opened it. Its `nonce` is a random 64-bit
number the node draws for that connection. Its `observed_address` is the peer's address as the node sees it, the
other end of the connection, encoded as an address is (1.1). The node checks nothing of the one it receives: the
transport keeps it to announce the node's own address to that peer (1.5).

1. The `nonce` is one we sent on a connection we opened, or the handshake came on a connection we opened and
   the `nonce` is one we sent on any connection → disconnect both connections: we dialed ourselves, and they
   are that connection's two ends. Bitcoin Core's inbound end disconnects before it sends its own `version`;
   ours has sent its `Handshake` by then, so the outbound end checks too, and whichever handshake arrives
   first ends both. The outbound end is then never a peer whose handshake was taken.
2. Wrong `chain_id` → disconnect.
3. A `version` below the `min_version` of the next block's upgrade → disconnect, no points (item 38).
4. Otherwise remember the peer's `relay_txs` and `version`, and log the warning of item 38 if it is due.
5. Peer's `work` > ours → `GetHeaders(locator)` to it (sync, section 3).

A peer whose `Handshake` has not arrived `request_timeout_secs` after its connection came up is disconnected, so
that a connection that says nothing does not hold a place.

### 2.2 Received `TxAnnounce(List[tx_hash])` (from any peer)

Per `tx_hash`:

1. We already hold the transaction (its signature verified) → ignore, unless we hold it only with a reverted or
   pending block: then it is offered to the pool from the data we hold, with no fetch (5.3 E10), and the announced
   copy is fetched (step 3) if the pool refuses it for a rule, which may be of its keys. A pending block that misses
   a copy of it, signed by the keys it lists, makes the announcer a source of that copy whatever we hold (step 2 or
   3). If all stored entries for this hash are proven (8.7) and no signed copy is held,
   fetch the announced copy once no pending block or block of the current chain
   lists it (step 3). A failed signature check applies only to that authorization.
   Another signature of the same body may be valid (section 5).
2. We already requested it from another peer → remember this announcer as a fallback, and wait.
3. Otherwise → `GetTxs` to the announcer (one request for all the hashes of the announcement that reach this step;
   `GetListedTxs` with the entry of the copy a pending block misses, for one a pending block misses).
   An **outbound** announcer (we dialed it) is asked at once. An **inbound** one (it dialed us) is asked only
   `inbound_tx_request_delay` after it announced, 0.3 seconds as **a placeholder** (Bitcoin waits 2 seconds);
   an outbound peer that announces the transaction meanwhile is asked at once, and the inbound announcers
   become its fallbacks when their delay ends. Any address can connect inbound and announce every transaction
   first: asked at once and silent, it would hold each one back by `request_timeout`, having sent nothing
   invalid. The cost is that a transaction only inbound peers announce, a wallet's among them, is fetched
   that much later at every hop.
4. The returned transaction is checked in this order: its nonce is the account's nonce, the
   balance covers the most it can cost, and only then its authorization. All three pass → it is **valid on our
   head's state** and enters the pool → `TxAnnounce` to **all pool peers except the one that sent it and those
   whose `known_inventory` still has its hash** (5.2). Not to non-pool peers.
5. Invalid authorization → *policy:* 16 points, which **ban** the announcer (4.8) → `GetTxs` to the next fallback
   announcer.
6. Not valid on our state → don't forward. **No penalty**: the peer may be on another head.
   - Its nonce is already used on our chain, its nonce is ahead of the account's, or the account does not have
     enough balance → drop it, with its authorization not verified.
   - A same-nonce offer that loses the action, delay or fee comparison in item 34
     is dropped before signature verification (4.4 step 4). If another producer
     puts it in a block, the node fetches it with that block (2.5 step 5).
   - The keys that signed it are at fault (a wrong or repeated key, too few or too many) → ask the next fallback
     announcer, as in step 7. The hash does not cover the signers, so another peer can have a copy signed by the
     right keys. This includes a copy that a pending block takes (4.4 step 3) and the head's state refuses. When the
     body or the policies in force are at fault, such as a row the policy does not have, no copy can pass, and the
     request ends as after any other refusal.
7. `NotFound` or timeout → `GetTxs` to the next fallback announcer, or `GetListedTxs` with the entry of the copy
   a pending block misses, if one does (4.5 step 5). A `NotFound` for an entry first asks the same peer for any
   other entry a pending block misses that it has not declined (2.5 step 5).

**The wait of a new inbound peer.** For `inbound_tx_wait_secs` after an inbound connection came up, 20 seconds as **a
placeholder**, the peer is **new**, and the node puts off the work for it that is costly to the node and free to the
sender. A garbage signature is such work: with the peer dropped at the first one, each connection buys one
verification, and the wait bounds them to the inbound slots over `inbound_tx_wait_secs`. While a peer is new:

- What it announces is held with the peer, up to `max_tx_announces_tracked_per_peer` hashes (4.3), and handled as
  an announcement of that moment once the wait ends (at the next clock tick). A peer that disconnects first takes it
  with it. It does not count as a request in flight or as delayed, so another announcer is asked no later for it.
- It is asked for the proven ranges that extend the proven chain (8.5) only if no established peer is connected.

Everything else is served and accepted as from any peer. Blocks do not wait: a new peer is asked for the transactions
a pending block lacks, and synced from, since the node asks for those only after it checked the proof of work of the
block that lists them. A new peer that relays another's block can still answer with a garbage signature, one a
connection. A sync of an interval (8.5) can cost the verification of a proof before any proof of work is checked; the
limit on such syncs at one head bounds those. A peer the node dialed is never new.

### 2.3 Received `GetTxs(List[tx_hash])` or `GetListedTxs(List[tx_entry])`

1. Reply `Txs` with verified signed copies. For `GetTxs` prefer the pool, then any
   signed copy held for a pending block or stored on any fork. A lookup by hash
   scans the `txs` entries with that prefix until it finds signatures (5.1).
   For `GetListedTxs` match the exact entry in memory or look it up directly in `txs`.
2. Return `NotFound(List[tx_hash])` for entries with no matching signatures.
   A proven entry still has a body available through `GetBodies` (8.7).

### 2.4 Received `GetBlockTxHashes(List[block_hash])`

A peer can request up to eight blocks at once. Each block's transaction list holds at most
8,192 entries on the wire. The same list limit applies to `BlockAnnounce`. The network can
set a lower limit for block production and validation. Eight lists of the maximum size and
space for eight missing hashes require 41,157,161 bytes, within the 40 MiB frame limit.

1. Reply `BlockTxHashes` with the transaction list (each hash with its public keys, item 35) of every requested block we
   store or hold as pending (the receiver checks each list against the header's commitment).
2. Add `NotFound(List[block_hash])` for the rest.

### 2.5 Received `BlockAnnounce(header, List[tx_entry])`

1. Block already known → ignore. Two exceptions: if it is still pending here, the announcer is another source
   of the transactions it lacks (step 5; 4.5 step 1); and if only its header is held, the block goes on from
   step 7 with the announced list.
2. Parent unknown → don't store, don't relay. The header is held to the proof of work of the target it carries
   itself (without the parent, the target it must carry is unknown): a failure → disconnect (no ban). Then
   → `GetHeaders(locator, stop_hash = the block)` to the announcer, which may hold it off its chain (3.3 step 3).
   The gap is filled as in section 3. The headers of that listing are synced ones and are not relayed, but for
   the announced block's: once the listing stores it, it is relayed as a `HeaderAnnounce` (step 6), and a peer
   that lacks the headers under it asks for them in turn. The
   listing is not held to the work the peer claimed (3.8): it need not end at the peer's head. It must reach the
   block: the target the block carries may be the easiest, so its proof of work alone costs the peer nothing,
   and a listing that ends without the block's header held, at the peer's head or at a full page that brings
   no header the node did not hold (3.5 step 3), costs it a point (4.8). One
   that stops earlier, at a header too far ahead in time or at one whose ancestors the difficulty rule reads
   are not held, costs nothing, and so does a full page that brings a header and ends before the block: the
   next page is asked for. One listing at a time is open to a peer, from its first request to its
   last page, the wait for the backlog to drain between two pages included (3.7), so a block the peer
   announces meanwhile starts none. With the parent held, a block or a header the node does not hold yet whose chain does not pass
   through the last final block is dropped silently, before any other check: not stored, not relayed, and
   at no cost to the peer (3.8). A listing that hangs below that block is cut by this node. One asked up to
   a block the peer announced then costs the point of a listing that did not reach the block: the header
   that cut it is not checked, so such announcements would otherwise be free.
3. Invalid proof of work (the AuxPoW is no proof of work of this header with the target's work, 6.1), or the
   transaction list doesn't match the header's commitment → drop, disconnect (no ban). A failed AuxPoW says
   nothing about the block: the block is not marked invalid, and is accepted when it comes with a good AuxPoW.
4. Entries list up to twelve sender keys and six guardian keys, ordered within each role.
   The active policy determines the exact counts at execution. A held copy
   failing a stateless check such as price or positive amounts invalidates
   the block without a penalty for the peer (4.5).
5. Transactions missing → **send** `GetListedTxs` with their entries to the announcer, and **don't wait** for the
   reply before step 6.
   - `NotFound` for some → a transaction that pending blocks list under other keys too, with a copy of another
     entry still missing, is asked of the same peer for that entry, one entry it has not declined at a time: it
     may hold either copy. Then → `GetListedTxs` to another peer that announced the same block. With no other announcer yet,
     the request is dropped, and the next peer to announce the block, or to list its header in a sync, is asked
     (4.5 step 1): at once for an announced block, and within the sync's window for a listed one (3.5 step 4).
     Until then the node asks the block's announcers again by itself, every `request_timeout` (4.5 step 5): a
     peer that forwarded the block before it held the transactions (step 6) holds them once it has validated
     the block, and tells nobody.
   - Invalid signature → ban that peer (policy). The block stays pending until a valid signature arrives.
6. The header passed its checks and the list matches its commitment → the header is **stored** and relayed
   to **all peers except those known to have it**, pool and non-pool, right now and
   once: before the transactions are fetched and whatever the block's validity turns out to be, so the fetch
   delay doesn't compound across hops. The list goes with the header, as a `BlockAnnounce`, only if we go on to
   fetch the block ourselves (step 7): its chain has at least the work of ours, a tie included, we hold or
   are fetching the block under it, and its announcer is under its cap of pending blocks (4.5 step 7). Otherwise the header goes alone, as a `HeaderAnnounce`: a list is relayed
   as transactions are, only for a chain that has the work, and a node relays no list it could not serve.
   This is independent of the relay of transactions. A block that
   descends from an invalid block is invalid too, and its header is stored and relayed all the same, alone: its
   proof of work was paid for.
7. The transactions are fetched (step 5) only if the block's chain has **at least the work of our current
   chain** and passes through the last block the finality windows decided (4.10) and the highest block the node can no longer revert (5.6); a block of a fork with less work stays a header (4.5 step 6). A fork that reaches the chain's work
   from below has the lists of its headers asked of the announcer of the block that got it there, lowest
   block first (3.5 step 4). That announcer may hold those headers alone and be fetching the lists itself: a
   list it lacks of a young block is asked for again, and one of an old block has its own chain asked for (3.5 step 4).
8. The block is validated, **state included**, when it joins our current chain (it extends the head, or we
   switch to its branch; 4.5 step 10, 4.6). Nothing is relayed then: step 6 did it.
9. Invalid → the header stays, marked invalid with what descends from it. **No ban**: the peer relayed it
   honestly before validating. The transactions of a stored block that failed state validation are still
   served to a peer that asks (2.3, 2.4).

**Received `HeaderAnnounce(header, aux_pow)`.** The header is handled as that of a `BlockAnnounce`: one we hold
is not stored or relayed again; parent unknown → step 2; the header checks of step 3; then it is stored and
relayed as a `HeaderAnnounce`, once (step 6). It comes with no list. If its chain has at least the work of
ours, the lists of the headers on it whose blocks we lack are asked of the announcer, lowest block first
(`GetBlockTxHashes`, 3.5 step 4), and each block then goes on from step 4. A `HeaderAnnounce` of a header we
hold already does the same with its sender, for the headers whose blocks are not being fetched and that are not
queued with that sender already.

### 2.6 Received `GetHeaders` / `Headers`

See section 3 (header sync and gap filling).

### 2.7 Own block found: a proof of work for a candidate

A miner hands the proof in with `submitauxblock` (6.8); nothing of it comes from a peer.

1. The block hash is not a candidate the producer remembers on the current head → the call is refused: the
   head moved, or the proof is late (6.5).
2. The proof fails (6.1) → the call is refused. The candidate stays: another proof may complete it.
3. `BlockAnnounce(header, aux_pow, List[tx_entry])` to **all peers**, pool and non-pool: we validated it ourselves.
4. Serve the `GetListedTxs` and `GetTxs` that follow (2.3).

### 2.8 End-to-end examples

Who sends what to whom in common situations. Notation:

- `P1…P4` = producers (pool peers).
- `N` = a non-pool peer.
- `W` = a wallet.
- `New` = a node syncing from genesis.
- `[...]` = local work.

#### Connection setup

```
P1 ── preamble: magic, chain ID (in the clear) ──▶ P2
P1 ⇄ P2  TLS 1.3 with the X25519MLKEM768 key exchange (1.4); all that follows is encrypted
P1 ── Handshake(version, chain_id, relay_txs, head, work, nonce, observed_address) ──▶ P2
P2 ── Handshake(version, chain_id, relay_txs, head, work, nonce, observed_address) ──▶ P1
[both: a version older than the next block's upgrade needs → disconnect (item 38)]
[if P2's total work > ours → start sync, section 3]
```

`relay_txs` does not change how blocks reach a peer: every peer gets a block after the cheap header checks.

#### A transaction enters the network

```
W  ── Handshake(relay_txs = false) ⇄ P1      (a wallet is a peer like any other)
W  ── TxAnnounce(t) ──▶ P1
P1 ── GetTxs(t) ──────▶ W
W  ── Txs(t) ─────────▶ P1               [valid on the head's state; verify signature → pool]
P1 ── TxAnnounce(t) ──▶ P2, P3           (not to W)
P2 ── GetTxs(t) ──────▶ P1
P1 ── Txs(t) ─────────▶ P2               [verify signature → pool]
P2 ── TxAnnounce(t) ──▶ P3, P4           (not to P1: it announced t to P2)
P3 [already fetching t from P1 → ignores P2's announce, keeps P2 as a fallback source]
```

Each node downloads the signature **once** and forwards only **after** verifying it and admitting the transaction to its
pool, which means it is valid on the node's own head.

#### A producer finds a block, peers already hold its transactions (the common case)

```
M  ── createauxblock(address) ──▶ P1     (M = a miner on P1's mining calls, 6.8; it is no peer)
M  [finds a proof of work for the hash of the candidate B]
M  ── submitauxblock(B, proof) ──▶ P1
P1 [proof ok → block B]
P1 ── BlockAnnounce(B) ──▶ P2, P3, N     (P1 validated B, so it goes to all its peers)
P2 [PoW ok, holds all transactions]
P2 ── BlockAnnounce(B) ──▶ all its other peers     (right after the cheap checks)
P2 [B extends the head → apply to the state: nonces and balances ok]
```

No transaction traffic at all: a block is a header plus its transaction list, each hash with the public keys
that signed it.

#### A block arrives with a missing transaction

```
P2 ── BlockAnnounce(B: t1, t2, t7) ──▶ P3
P3 [PoW ok; holds t1, t2; t7 missing → B is pending]
P3 ── BlockAnnounce(B) ──▶ all its other peers    (relayed before validation)
P3 ── GetListedTxs(t7) ──▶ P2                     (from the announcer)
P2 ── Txs(t7) ─────▶ P3                           [verify t7's signature → validate B → apply B]
```

#### The announcer doesn't hold the transaction either *(policy)*

A peer relays a block before validating it, so it may not hold all its transactions yet:

```
P2 ── BlockAnnounce(B) ──▶ P3        (P2 itself is still fetching t7)
P3 ── GetListedTxs(t7) ──▶ P2
P2 ── NotFound(t7) ──────▶ P3
P3 ── GetListedTxs(t7) ──▶ P4        (P4 also announced B to P3)
P4 ── Txs(t7) ───────────▶ P3
```

With no other announcer, P3 asks P2 again after `request_timeout` (4.5 step 5). Nothing else would tell it
that P2 holds `t7` by then: P2 announces a transaction when it pools it, and `t7` joined P2's chain with B.

```
P2 ── BlockAnnounce(B) ──▶ P3        (P2 itself is still fetching t7; P3's only peer)
P3 ── GetListedTxs(t7) ──▶ P2
P2 ── NotFound(t7) ──────▶ P3
P2 [t7 arrives → validate B → apply B]           (t7 is in B: not pooled, not announced)
P3 ── GetListedTxs(t7) ──▶ P2        (`request_timeout` after the first request)
P2 ── Txs(t7) ───────────▶ P3        [verify t7's signature → validate B → apply B]
```

#### A node without a pool

```
P1 [validated B]
P1 ── BlockAnnounce(B: t1..t200) ──▶ N
N  ── GetListedTxs(t1..t200) ─────▶ P1     (N holds no transactions)
P1 ── Txs(t1..t200) ──────────────▶ N      (P1 holds all: it validated B before announcing)
N  [validate, apply] ── BlockAnnounce(B) ──▶ its peers (after validation)
```

#### Unknown parent

```
P2 ── BlockAnnounce(B102) ──▶ P3            (P3 doesn't know B101)
P3 [don't store, don't forward]
P3 ── GetHeaders(locator) ──▶ P2
P2 ── Headers(B101, B102) ──▶ P3            [check links + headers]
P3 ── HeaderAnnounce(B102) ──▶ its other peers   (the announced block, now linked)
P3 ── GetBlockTxHashes(B101, B102) ──▶ P2
P2 ── BlockTxHashes ─────────────────▶ P3      [check each list against its header's commitment]
P3 ── GetListedTxs(B101's missing) ──▶ P2   (block by block)
P3 ── GetListedTxs(B102's missing) ──▶ P2
```

Each block received this way then goes through the checks of a `BlockAnnounce`. Of the headers, only that of
B102, the announced block, is relayed (2.5 step 2).

#### New node sync from genesis (testnet: no snapshots)

```
New ── Handshake ──▶ P1                      (learns P1's head + total work)
New ── GetHeaders(genesis) ──▶ P1
P1  ── Headers(1..k) ────────▶ New           (repeat until P1's head)
New ── GetBlockTxHashes(1..j) ──▶ P1
New ── GetListedTxs(block 1) ──▶ P1          (block by block)
P1  ── Txs ──────────────────▶ New           [verify signatures, validate, apply block 1 to the state]
...  until the head
New [synced] → handles BlockAnnounce / TxAnnounce like any node; may produce blocks (if a producer)
```

#### Two blocks at the same height

```
P1 ── BlockAnnounce(A, height 100) ──▶ P3     relay; extends the head → apply
P2 ── BlockAnnounce(A', height 100) ─▶ P3     relay; the same work as the chain → fetch, stateless
                                              checks, store; its nonces and balances are NOT checked
...
P4 ── BlockAnnounce(C, height 101, parent A') ──▶ P3
P3 ── BlockAnnounce(C) ───▶ its other peers
P3 [A' chain now has more work → switch: revert A, apply A' then C, checking nonces and balances]
```

A block of a fork with less work than the chain is relayed as a `HeaderAnnounce`, without its list, and kept
as a header alone (2.5 steps 6 and 7).

#### A fork that catches up

```
P2 ── HeaderAnnounce(A) ──▶ P3              (less work than P3's chain: stored, relayed, nothing fetched)
P2 ── HeaderAnnounce(B, parent A) ──▶ P3    (the fork now has the work of P3's chain)
P3 ── HeaderAnnounce(B) ──▶ its other peers
P3 ── GetBlockTxHashes(A, B) ──▶ P2
P2 ── BlockTxHashes() + NotFound(A, B) ──▶ P3     (P2 is still fetching the lists itself)
P3 ── GetBlockTxHashes(A, B) ──▶ P2         (30 s later)
P2 ── BlockTxHashes(A, B) ──▶ P3            [then the transactions, block by block]
```

The lists of a fork exist only where it had the work when it was announced, so they travel from there hop by
hop (3.5 step 4).

#### Reorg

```
P3 switches from chain …A to chain …A'–C
P3 ── GetListedTxs(entries of A'/C that P3 lacks) ──▶ announcer         (before the switch: a block
                                                                         with a missing transaction is pending)
P3 [revert A: from its undo record]
P3 [apply A', then C: every nonce and balance checked]
```

Transactions of the abandoned block A go back to P3's pool if they are still valid on the new chain and not included
in it. Nothing is sent for this.

#### A fork that fails state validation

```
P3 on chain …A–B.  Stored side branch A'–C'–D' gets more work.
P3 [revert B, A; apply A' ok; apply C' → a transaction has a wrong nonce]
P3 [mark C' and D' invalid; A' alone has less work than A–B → revert A', apply A, B again]
```

No message is sent and nobody is penalized: the peers that relayed C' forwarded it before, or without, validating its
state. The PoW on C' and D' is the cost of this to whoever made them.

#### Invalid signature

```
X  ── Txs(t, invalid signature) ──▶ P1
P1 [verify fails] → 16 points for X, which ban it; disconnect
P1 ── GetTxs(t) ──▶ next announcer of t (if any)
```

If a pending block needs `t`, it stays pending until a **valid** signature arrives from one of its announcers, or until
it is forgotten.

#### Invalid block relayed

```
P2 ── BlockAnnounce(B) ──▶ P3       (B passes PoW, fails a later rule, e.g. a sender's balance is too low)
P3 ── BlockAnnounce(B) ──▶ its other peers     (before validation)
P3 [validation fails] → B's header stays, marked invalid; NO ban of P2
```

Each peer that P3 relayed B to rejects it the same way.

---

## 3. Header sync and gap filling

Copied from Bitcoin's **headers-first sync** (Bitcoin Core since 0.10, 2015). One mechanism covers three situations:

| Situation | Trigger |
|---|---|
| A block arrives whose parent we lack (gap of 1 block or of thousands) | `BlockAnnounce` with an unknown parent (2.5 step 2) |
| A peer has a better chain | Its `work` in the `Handshake` is higher than ours (2.1 step 5) |
| A new node joins | It knows only genesis (testnet: no snapshots, replay from genesis) |

### 3.1 Messages

- `GetHeaders(locator, stop_hash?)` → `Headers(List[(header, aux_pow)])`
- then `GetBlockTxHashes(List[block_hash])` → `BlockTxHashes` + `NotFound` (2.4)
- then `GetListedTxs(List[tx_entry])` → `Txs` + `NotFound` (2.3)

`Headers` carries each header with its AuxPoW, and no transactions. A block's transaction list can be long, so it
is fetched separately, after the header chain's links and each header's target and proof of work were
checked (3.5 step 1). An AuxPoW is at most 18,490 bytes (a coinbase transaction of up to 16,384 bytes and two
Merkle branches), so a reply of 500 headers is at most about 9.3 MB; an AuxPoW from a miner that works on this
chain alone is under 250 bytes.

### 3.2 The block locator: how to walk back without knowing the missing hashes

We don't send the hashes we're missing; we send hashes we **have**. The peer holds the full chain and finds where
ours and its own meet.

The locator lists blocks **from our best chain**, from the head backwards:

- the **10 most recent**, one by one;
- then with a **doubling step** (2, 4, 8, 16, … blocks apart);
- **always ending with genesis**.

```
locator = []
step = 1
h = head_height
while h > 0:
    locator.append(hash_at(h))
    if len(locator) >= 10:
        step *= 2
    h -= step
locator.append(genesis_hash)
```

Size is about log₂(height) + 10 hashes: ~30 hashes (~1 KB) for a million blocks.

- The dense first 10 entries find a **recent** fork exactly. Recent forks are by far the most common.
- The doubling steps find an **old** fork in a few dozen hashes, at the cost of a few headers sent twice.
- Genesis guarantees a match on the same network.

### 3.3 Serving `GetHeaders` (the peer's side)

1. Go through the locator in order. The first hash on our best chain is the **fork point**. Nothing matches (not
   even genesis) → a different network → disconnect.
2. Reply `Headers` with our headers after the fork point, up to a maximum count (at most 500; Bitcoin: 2,000) or up to
   `stop_hash`. A sync gets the current chain: the blocks this node validated and mines on.
3. A `stop_hash` that names a header we hold **off the current chain** asks for its branch: the fork point is
   then the highest locator hash on the branch, that header included, or else the first locator hash on the
   current chain at or below the branch, and the reply is the headers after it on the way to `stop_hash`, with the same maximum. We walk
   down from `stop_hash` no more than that maximum of headers: a branch that meets neither a locator hash nor
   the current chain within it gets an empty reply, so a request costs a page's work however long the
   branch. A peer
   names the block it was announced and cannot link (2.5 step 2), which we may hold as a header alone: we
   relayed it without it being on our chain. No such locator hash → disconnect, as in step 1.

### 3.4 Examples

Our chain ends at block 100. A peer announces block 105, whose parent (104) we lack.

```
Our locator (heights): 100 99 98 97 96 95 94 93 92 91 | 89 85 77 61 29 | 0
                        └──────── 10 one by one ─────┘   └─ doubling ─┘  genesis
```

| Case | First locator entry on the peer's chain | Peer replies |
|---|---|---|
| A. Same chain, we're just behind | 100 | `Headers(101 … 105)`: all the middle blocks, in one round trip |
| B. We forked at 95 (our 96–100 are a side chain) | 95 | `Headers(96′ … 105)`: its branch from the fork point |
| C. We forked long ago, at 70 | 61 | `Headers(62 … )`: a few blocks before the real fork; we skip the ones we have |

### 3.5 Receiving `Headers`

1. The first header must link to a block or header we hold (the fork point), and each next header to the
   previous one. Each must pass the header checks of a relayed block (4.5 step 3): its upgrade, the target its
   ancestors prescribe, its AuxPoW as that target's worth of work (6.1), the height after its parent's
   (item 37), and a timestamp after its parent's and within the bound (6.3). Otherwise → drop, disconnect. A
   header we hold already is not checked again. A header we do not hold whose chain does not pass through
   the last final block (3.8) is dropped silently and ends the sync: no further page is asked for, the peer
   is not held to the work it claimed, and it is not penalized, but for the one point of a listing asked up
   to a block it announced that ends so without that block's header (2.5 step 2).
2. Store each header as it passes, with its AuxPoW and without its block's transactions (status `HeaderOnly`,
   5.1). One whose parent is invalid is stored invalid, and its list is never asked for. We now know the peer's
   chain and its total work, before downloading any transaction. Synced headers
   are not relayed, but for the header of a block the peer announced that the listing was asked up to (2.5 step 2);
   the head a sync reaches is announced once (3.6).
3. The reply was full (= maximum count) → `GetHeaders` again, with a locator built from the **last header received**,
   so the peer continues from there. Repeat until a reply is shorter than the maximum: we've reached the peer's head.
   A listing asked up to a block the peer announced (2.5 step 2) also ends at a full reply that brings no header
   we did not hold: held headers are not checked again, so such pages would keep it open at no cost to the peer.
   It then costs the peer one bad point (4.8) if the block's header is still not held, as a listing that ends
   at the peer's head without it does.
   A listing of the peer's chain may list headers another peer gave first, so it goes on through full replies
   of held headers while each ends at more work than the reply before it. One that does not ends the listing:
   the same held page sent again and again would otherwise keep the node syncing (3.7) at no cost to the peer.
   No further page is asked for, the peer is not penalized, and the work-claim check of 3.8 does not hold it to
   the work it claimed: a peer whose chain changed under the listing answers from further down. A block the
   peer announced while the listing was open started none (2.5 step 2): its next announcement of a block we
   cannot link asks for the headers up to it.
   A header stamped more than `F` ahead of the local clock (6.3) ends the listing where it stands, full reply or
   not: it and the headers after it are not taken, no further page is asked for, the peer is not penalized, and
   the work-claim check of 3.8 does not hold it to the work it claimed. The peer's next announcement of a block we cannot link
   lists them again.
4. **Download the transactions block by block**, lowest block first, from the same peer, **only if the chain
   the headers end at has at least the work of our current chain**: `GetBlockTxHashes` for the transaction lists
   (several blocks per request), then `GetListedTxs(the entries we lack)`, for several blocks in parallel.
   The headers of a chain with less work stay headers: nothing is asked for them. Each fetched block goes
   through stateless validation and is stored (section 4). Its nonces and balances are checked when it joins the
   current chain: at once if it extends the head, otherwise when the new chain has more work and the node switches
   to it (4.6). While the lists and transactions of a peer's headers are as many as its cap
   (`max_pending_headers_per_peer`), its next page of headers waits: the headers stay no more than a page ahead
   of the blocks being fetched.
   - **A list the peer pruned.** A pruned node keeps every header and lists it, and lacks the lists of its old
     blocks (5.6). A list missing from a reply is taken for pruned, which is no fault, when both hold:
     - the block is stamped at least the time finality takes (`D + 2L`, 4.10) before our clock. A pruned node
       keeps the blocks of twice that time, so it still holds a younger one unless blocks came at twice their pace;
     - the peer listed the block in its own chain, one it validated: in a listing not asked up to a block (3.3).

     We ask that peer for no list of a block stamped at or before the highest it lacks so, for the rest of the
     connection: timestamps grow along a chain, so these are the blocks up to that one, and a newer block of a fork
     from below it is still asked for. Its queued headers stay and wait: once we hold the blocks at their head,
     from other peers, it is asked for the ones after. Blocks that old of a chain it did not list are not queued
     with it. While they wait we are not synced (3.7), but the wait holds back neither an interval (8.5) nor the check for a stale tip, and the peer's connection may be the one
     closed for an extra one (1.1). When no peer that listed the block is left to ask for it, the log names it,
     and names another only once we wait for another.

     An old block the peer did not list so may be one it has yet to fetch, as a peer that is syncing itself and
     relayed the headers above. It costs nothing either: the peer's queue is dropped and its own chain asked
     for. If that holds the block, the list is asked for again, and is pruned if missing; if not, the
     peer's next announcement starts over. While another listing of the peer is under way its chain cannot be asked
     for, so the queue stays and the list is asked for again 30 s later. A node with no finality windows takes no
     list for pruned.
   - **A list the peer lacks.** A younger block's missing list is a fault. A peer relays a header before it fetches the block (2.5 step 6), so it may
     hold a header whose list it is still fetching itself. A `BlockTxHashes` reply that lacks a list asked for
     leaves that header and those after it queued, and they are asked for again 30 s later: the time a
     relay needs to fetch the block. Each such reply is a minor fault of the peer (one bad point, 4.8). With
     the scores halved each minute (4.8), a peer that gave headers and never has their lists is disconnected
     at its fourth or fifth such reply in a row, by where in the minute the first one fell: a minute and a
     half to two minutes after it. So no sync waits
     on it for good, and no count of retries ends the asking. Headers whose chain has less work than our
     current chain by then, or leaves the last block the finality windows decided (4.10) or the highest
     block the node can no longer revert (5.6), are not asked for
     again: they leave the queue. When the first list the reply lacked is of such a header, the reply costs
     the peer no bad point, and the headers left in the queue are asked for with no wait: the reply is read
     up to its first missing list, so it says nothing of theirs. And
     whenever our chain gains work, the headers queued on which no queued chain has that work
     are taken out, before the next lists are asked for.
   - **A block that is already pending.** A header of the sync may be of a block the node holds as pending,
     from an announcement or from another peer's sync. The peer is then another source of it, and the block joins
     this sync's window like the others: what it lacks is asked for within the window's blocks in flight, not all
     at once. A peer's headers can cover every pending block; asking for all they lack in one go would queue more
     requests than a peer's send queue holds (2, "One message for many hashes"), which drops the peer at every
     redial. One pass asks for at most 4,096 transactions for the same reason (`max_sync_txs_per_pass`), or for
     one block's if that block alone lacks more; the rest of the window follows as its blocks are stored. A block
     that is in the window with every request for it given up (`NotFound`, a timeout) is asked for again when
     the peer lists it again: it goes back to the head of the sync's queue, so within the same caps.
   - **When a sync's block goes.** A sync's pending block can be forgotten, by age or past the held-bytes cap
     (4.5 step 8); its header stays. A queued header whose parent is then neither stored nor pending by the
     time its transaction list arrives ends the queue there, with no fault of the peer's: its queued headers are
     dropped. The peer's next page of headers, or its next announcement of a block on that chain, queues the
     headers again from the forgotten block up, since they are all held.
     A header whose target the Work rule (4.1) cannot compute, because it reads an ancestor this node does not
     hold (a node that synced an interval holds none below it, 8.5), is not judged by it: the sync ends there in
     the same way, and the peer is not disconnected for a wrong target. A bad AuxPoW against the declared
     target still disconnects the peer. An announced block in that state is handled as a block with an unknown
     parent (4.5 step 2).

*Later optimization* (Bitcoin): download blocks from **several peers in parallel**. Bitcoin uses a moving window of
1,024 blocks with at most 16 in flight per peer.

### 3.6 Small gaps vs big gaps

- **Small gap** (we missed a few blocks): one `GetHeaders` round trip, one `GetBlockTxHashes`, then `GetListedTxs` only for
  transactions we lack. These are usually few, since transaction relay already gave us most of them.
- **Big gap** (offline for days, or a new node): many `GetHeaders` rounds, then nearly every transaction is missing,
  so it's
  a bulk download. This is where parallel download pays off.
- **Forwarding during sync** *(policy)*: don't announce the historical blocks we fetch; peers already have them.
  Announce only our new head once caught up. A block that was announced with a gap under it is
  not relayed on arrival (2.5 step 2): its header is relayed, as a `HeaderAnnounce`, once the listing that fills
  the gap stores it.

### 3.7 When is a node synced? *(policy)*

- Synced = the last `Headers` reply was shorter than the maximum, **and** every block up to that head is validated
  and applied to the state. A listing that ended at a header stamped more than `F` ahead of the local clock (3.5
  step 3) counts as ended too, at the last header taken: the node does not accept the rest yet, so it is synced
  on what it took. So does a listing of the peer's chain that a full reply of held headers ended (3.5 step 3),
  at the headers held.
- **Production waits once, after a start, until the node has caught up.** It has caught up when its head is stamped
  within `RECENT_HEAD_INTERVALS` (144) block intervals of the clock, or when a peer has completed its handshake and no
  sync is under way. The node checks both before it handles a tick, a message from a peer, the end of a connection or a
  mining call. From then on, until the process ends, a sync by signatures does not pause production: the node hands out
  work on its current head, which is always validated, takes proofs for the candidates on it, and keeps them when a
  sync begins. A block it stores then competes like any other, and the chain with the most work wins (4.6). Bitcoin's
  wait also ends for good, once the head is less than 24 hours old, which is where the 144 intervals come from. The end
  of the first sync ends it here too, since a network that was stopped, or whose genesis is old, has no recent head.
  - A node with no peer produces, so that a network can start from one producer. While its head is not recent it has
    not caught up yet, and the wait still applies when its first peer connects. A recent head seen with no peer ends
    the wait for good all the same: the head may be old again when a peer connects, as after any later time without
    peers, and no sync by signatures pauses production then either.
  - A sync of an interval from proofs (8.5) pauses production at any time. A block of the node's own would move the
    head the interval starts at, and the interval would be discarded.
- **A sync request has a deadline.** A node is not synced while a peer owes it a `Headers` or a `BlockTxHashes` reply.
  A sync starts when a peer claims more work in its `Handshake`, or announces a block with an unknown parent, which is
  asked about once the block's proof of work is checked against the target it carries (2.5 step 2). A peer that has not answered a `GetHeaders` or a `GetBlockTxHashes`
  within `request_timeout` of the request is disconnected, and the node is synced again if no other peer is mid-sync.
  Each request has its own deadline, counted from when it was sent. A sync can also wait with no request in flight:
  for the headers and pending blocks held from the peer to fall under their cap (3.8). That count includes the pending
  blocks the peer announced, which end without an event of the sync. So every tick looks at each sync again: the wait
  lasts at most until those blocks are forgotten (4.5 step 8), and what the sync asks for next has a deadline.

### 3.8 DoS: fake low-work header chains

- An attacker can fork from far back (even genesis), where difficulty was low, and send a long chain of cheap but valid
  headers to fill our memory.
- **Bitcoin's defenses:**
  - a built-in **minimum chain work** constant: a header chain isn't accepted until its total work exceeds it;
  - since v24 (2022), **headers presync**: download the peer's headers keeping only a compact commitment, check that
    their total work beats our chain, and only then download them again and store them.
- **What the node does: the header floor.** A header is stored and relayed only if its chain passes through
  `S`, the node's last **final** block (4.10): the walk down from its parent meets the current chain at `S` or
  above. A header the node does not hold yet that does not is dropped silently, whether announced or listed (2.5,
  3.5): not stored, not relayed, no penalty, no disconnect, but for the one point of a listing asked up to
  an announced block that such a header cuts (2.5 step 2). One it holds already is handled as before, and
  the headers of an interval from proofs are not checked: they are on the chain the proof covers. There is no cap per sync. A fork from far back, where difficulty was low, hangs below
  `S` and costs the node nothing but the walk, which is at most as long as the headers it holds off its chain.
  - `S` is the last final block, not the last decided one. A locked block may yet be rejected by an operator,
    so the forks above the last final block are still collected, weaker ones included. After a lock no block
    becomes final, so the floor stays where it is.
  - With no finality windows `S` is genesis and every header on a header held is taken.
  - A header stored before `S` moved past its fork point stays stored, and nothing is taken on top of it.
    Deleting such headers when `S` moves is left to do.
  - **Not covered:** a node whose last final block is far below the tip, at its first sync or after a long
    stop, takes every fork above that block until it catches up. Bitcoin's presync or a minimum chain work
    would cover it: open, for mainnet (3.9).
- A peer whose header chain ends with less work than it claimed in its `Handshake` is disconnected. A listing
  asked up to a block the peer announced (2.5 step 2) is not held to the claim: the block may be off the
  peer's chain. Nor is a listing the header floor cut, or one that a full reply of held headers ended at no
  more work than the reply before it (3.5 step 3): this node ended it.

### 3.9 Open questions

- Parallel transaction download across peers: testnet or later?
- A `GetBlockBodies` message returning a block's transactions directly, to save the hash round trip when a node
  holds none of them (sync from genesis).
- The exact "synced" definition (head age?).
- **Fake low-work header chains (3.8)** above the header floor, which is far below the tip at a first sync or
  after a long stop: how to handle them on mainnet (a minimum-chain-work constant, or Bitcoin's presync).
- Sync from a snapshot (a node's own choice, outside the protocol) and a chain proof: section 7. Fast sync, by
  proofs of the signatures: section 8.

---

## 4. Node work per message

Section 2 lists what a node **sends** for each message. This section is the **local work** in between: the checks, the
state they read and change, and which storage event of section 5 (E1–E10) applies. Header sync (`GetHeaders` /
`Headers`) is section 3; block production is section 6. Choices that are the node's own and not rules of the protocol
are marked *policy*.

### 4.0 State and where it lives

| State | Lives in (section 5) |
|---|---|
| Authorized transactions | The pool keeps signed copies in memory. Pending blocks keep only listed copies missing from both the pool and `txs`. Stored blocks use `tx_bodies` and `txs` (5.1). |
| Transaction pool: transactions valid on the head's state, one per sender | In-memory maps `pool`, `by_sender`, `by_price` (5.2) |
| Verdicts on authorizations | The pool and `held_for_pending` hold verified signed copies. Each `txs` entry holds verified signatures or a proven mark (8.7). Separate caches hold valid and invalid results for exact signed copies. |
| Stored blocks (all forks; stateless validation passed) and their total work | tables `headers`, `block_txs`, `tx_blocks` |
| Current chain and head | tables `main_chain`, `chain_meta` |
| Account balances, nonces, waiting fees and cancel counts at the head | `accounts` (5.1) and executor cache (4.2) |
| Stored policies and optional pending changes | `account_policy_states` (5.1) |
| Current alerts and retained raises by watcher | `watcher_history` (5.1) |
| The queue of delayed transfers and its next sequence number (read and written by the executor's rules for transactions) | tables `delayed_transfers` and `delayed_meta` (5.1), read from the storage and not cached (4.2) |
| Undo records of the current chain's blocks | table `block_undo` (5.1) |
| Pending blocks and the transactions only they need | maps `pending_blocks`, `waiting_on_tx`, `waiting_on_parent`, `listed_by_pending`, `held_for_pending` (memory only) |
| Invalid blocks | `status` in table `headers`: a block that failed stateless or state validation, and every header and block that descends from one |
| Requests in flight, what each peer has | maps `in_flight`, `known_inventory` |
| Bans | table `peer_scores` |

### 4.1 Two levels of validation

A block is valid when every rule below holds. The rules split by what they read:

| Rule | Reads | Level |
|---|---|---|
| **Upgrade**: `upgrade_id` is the ID of the upgrade in force at the parent header's height plus one (item 38) | parent header | stateless |
| **Work**: the target is the one the difficulty adjustment prescribes, and the header meets it | ancestor headers | stateless |
| **Commitment**: the Merkle root of the transaction list (each transaction hash with its signer-list digest, item 35) equals the header's `tx_list_commitment`; no hash twice | header + list | stateless |
| **Transaction count**. The list holds at most `max_txs_per_block` entries. | network limit and list length | stateless |
| **Signer lists**. Up to twelve sender keys and six guardian keys, distinct and ordered within each role. | committed transaction list | stateless |
| **Amount**: every listed recipient receives a positive amount | the block's transactions | stateless |
| **Recipients**: 0–16 addresses in strictly increasing byte order, excluding the sender | the block's transactions | stateless |
| **Price**. Every bid meets the minimum. Transfers and policy changes also respect the maximum (item 19). | the network bounds and each transaction's action and price | stateless |
| **Height**: `height` is the parent header's plus one (item 37) | parent header | stateless |
| **Timestamp**: `timestamp` is greater than the parent header's and at most `MAX_BLOCK_TIMESTAMP`. A timestamp more than `F` ahead of the local clock is not a rule of the block but of when a node accepts it (6.3) | parent header | stateless |
| **Authorization**. Each signature verifies on the transaction hash. Exact counts and selected public keys match the policies in force (item 30). | account state and transaction | signatures stateless, authority **state** |
| **Release**: the header's `release_commitment` is the root of the final outcomes of the block's release phase (item 30) | account state, the queue of delayed transfers | **state** |
| **Nonce**: each transaction's nonce equals its sender's nonce at that point of the block | account state | **state** |
| **Balance**: each sender's balance at that point covers the transaction's debit: amounts sent in that block + `gas × price`. A transfer that waits sends none in its block (item 30) | account state | **state** |
| **Delayed fee cap**: the fee of a transfer that waits and its sender's `waiting_fees` at that point are together within the `delayed_fee_cap` of the policy in force (item 30) | account state | **state** |
| **Gas**: the header's `gas_used` equals the sum of its transactions' gas, each computed in the state the transaction executes against; the total is `≤ block_gas_limit` | account state, the block's transactions | **state** |

- **Stateless validation** needs the block, its transactions and its ancestors' headers. It runs once for every
  block, on every branch, before the block is stored (4.5 step 9).
- **State validation** is the executor applying the block to `accounts` (4.2). It runs **only when the block joins
  the current chain**: when it extends the head, or when the node switches to its branch (4.6). A block of a side
  branch is stored with its state unchecked.
- **Authorization has two checks.** The node verifies each signature against the public key
  supplied with it and the transaction hash (4.4). This check is independent of account state.
  Execution checks the signing keys against the sender's and any required guardian's policies
  in force at that transaction's position in the block. A policy change can affect this second
  check even when the signatures still verify.
- **Pool rules and block rules.** The same bid can have a different cost in a different state.

  | | Pool (admission, 4.4) | Block (this table) |
  |---|---|---|
  | Price | network bounds (item 19) | same network bounds |
  | Nonce | the account's nonce at the head, and one transaction per account | the sender's nonce at that point of the block; an account may have several transactions in a block, with consecutive nonces |
  | Balance | immediate amounts + `gas × price` at the head | immediate amounts + `gas × price` at the point of execution |
  | Delayed fee cap | `waiting_fees` and the policy in force at the head | both at the point of execution, after the block's releases |

  In both, the amounts are those the transaction sends in its block: none for a transfer that waits, judged by its wait at the head in the pool and at its point in a block.

  The bid stays fixed. Gas and
  eligibility can still change after admission. A watcher can raise or clear an
  alert or a new policy can take effect. The producer executes the pool's transactions against
  the candidate block's state and timestamp (6.2). E6 describes pool checks after a head change.
- **Gas is stateful.** The body and committed keys determine the byte and signature
  charges. At each transaction's position, the node resolves the policies in force,
  counts distinct watchers consulted, checks which recipients exist and determines
  whether the transfer waits or the proposal grows the active policy (item 30).
  Before forwarding or storing a block, the node checks that the declared `gas_used`
  fits the block limit. The exact sum requires execution, so it can remain unverified on a stored
  side branch until the node applies the block.
- **Each listed payment amount is positive** (Amount rule). The reason: an account exists as
  soon as its address receives a transfer or a reward, and whether it exists decides the gas of the
  transfers that pay it. With positive amounts and a positive reward, a record that was created holds a balance,
  and one that spent everything has a nonce above zero, so **a record exists exactly when its balance or its
  nonce is not zero**. The `accounts` table then needs no marker for an account that exists and is empty: no row
  means no record. A zero amount would move nothing and create such an empty record.
- There are no skipped transactions: one transaction failing a state rule makes the whole block invalid.
- An empty block is valid.
- A transaction cannot appear twice on one chain: its nonce is used up the first time. No separate rule is needed.

### 4.2 The executor

The executor is a component of the node, not a separate role. It owns the account state:

- Table `accounts` (5.1) maps an address to its balance, nonce, waiting fees and cancel count after the
  current head. A missing address reads as zero for all four.
- Table `account_policy_states` (5.1) holds the full policy and optional
  pending change (item 31). Resolve the active policy at the transaction's
  block position. A missing row selects the initial policy (item 28).
- Tables `delayed_transfers` and `delayed_meta` (5.1): the **queue of delayed transfers**, one row per
  transfer that waits, under the key `(release time, sequence number)`, and the next sequence number to give
  out. The storage reads the queue in key order: the first row at or after a key. The executor's rules for
  transactions write a row when a transfer comes to wait, and the release phase of a block reads,
  deletes and rewrites rows (item 30); the node runs both for every block it connects
  (`Executor::apply_block`, item 34).
- A **cache** holds recently written account records. Connecting or disconnecting a block updates
  the cache and writes the changed rows to `accounts` in the same database batch as the head move
  (E4, E5). A read miss goes to `accounts`. Reads leave the cache and its eviction order unchanged.
- Table `watcher_history` (5.1) stores the optional current alert and bounded raises together,
  keyed by watcher address. Applying an alert updates this row. Disconnecting
  its block restores or removes the row in the same batch as the head change.
- Table `block_undo` (5.1): for each block of the current chain, its **undo record**: every state row the block
  wrote, as it was before the block. A state row is a row of `accounts`, `account_policy_states`,
  `delayed_transfers`, `delayed_meta` or `watcher_history`, key and value together. The record holds one
  entry per row, however many times the block wrote it, in key order: by table in that order, then by key. A
  row that did not exist before the block is held as absent, which for `accounts` is the empty record, for
  `account_policy_states` no stored policy, for `delayed_transfers` no transfer, for `delayed_meta` the counter
  at 0 and for `watcher_history` no current alert and no raises.
- There are no per-block state snapshots or state root.

`accounts`, `account_policy_states`, `delayed_transfers`, `delayed_meta` and `watcher_history`
form the **execution state** the current rules read when a
block is applied. The executor reads them and no other table. Its cache holds account records alone. While a block is applied, the rows it has read and written are held in front of the head's state, table by table for all five, each row with its value at the head for the undo record; a transaction that fails takes back what it wrote. The release phase also reads the queue in key order, from the head's state alone: it comes to no row that its own block wrote. A row put in the queue takes the counter's value as its sequence number and moves the counter past it; the counter is the number after the last one given out, so the greatest sequence number a row takes is 2^64 - 2, and a row after it is refused with nothing written. The rules of item 30 call these operations. `block_undo` is node storage, like the blocks and the transactions: the executor writes a block's
record and does not read it. The node reads the record of a block it disconnects and hands it to `revert` (E5).

Operations:

- **`apply_block(block, signers)`**, for the block after the head (items 30 and 34). First the **release
  phase** on the state the parent left, at the block's timestamp; the commitment to its final outcomes must be the
  header's `release_commitment` (6.1). Then each transaction in block order under the rules of item 30, with
  the keys the block lists for it (item 35) and the shared body. A signed entry and
  a proven entry execute the same way (8.7). After all transactions pass and the gas
  total matches the header, credit `reward_address` with the subsidy and all fees (6.4). The changes stay
  in the cache until the whole block passed; E4 then writes them, with the block's undo record: the earlier
  value of every state row the block wrote, in key order. A phase or a transaction that fails leaves the
  state unchanged, and the block is reported invalid.
  `build_block` fills a block from a producer's candidates (6.2). `releases`
  returns each hash and local effect in examination order, including reschedules.
  Both leave storage unchanged.
- **`revert(block, undo record)`**, for the head block only, with the record the node read from `block_undo`.
  Write back the earlier value of every row in the record; a row whose earlier value is absent is deleted. It
  reads no transaction and no state. The state is then the one after the parent; E5 writes it and deletes the
  undo record.
- **`view(address)`** → the account's record at the head. Incoming transactions are validated against it (4.4).

What this relies on:

- **A block can be reverted only while its undo record is kept.** The transactions alone are not enough: a
  policy change does not hold the row it replaces, and nothing in a block lists what its release phase did. A node keeps the
  records its retention says (5.6), and follows no chain that forks off below them.
- Two nodes hold the same state because they applied the same blocks. Nothing in the protocol lets them compare it;
  a bug in one executor shows up as a disagreement on a block's validity.
- The reward is minted **after** the block's transactions, so a producer cannot spend it in
  the same block.

### 4.3 `TxAnnounce(List[tx_hash])`

An announcement names transactions by hash alone. The node decides which to fetch.
It validates new copies as they arrive (4.4).

A new peer's announcement is held, and taken through the steps below once its wait ends (2.2).

Per `tx_hash`:

1. Ignore a transaction in the pool or on the current chain. Offer a signed copy held only
   for a pending block or with a side-chain block to the pool without another fetch or signature
   check (E1 step 3). If the pool rejects that copy with `Refusal::RuleNotMet`, fetch the
   announced copy, which may have different signers. If the node holds only proven entries,
   fetch a signed copy once no pending or current-chain block lists the hash (8.7).
   If a pending block lacks a particular signed copy, the announcer is a source of that
   copy regardless of what else the node holds (4.5 step 1).
2. In `in_flight` → add this peer as a fallback announcer. Otherwise, from an outbound peer, send `GetTxs` to
   this peer (`GetListedTxs` for a copy a pending block misses, 4.5 step 5) and add an `in_flight` entry (E10).
3. Otherwise, from an inbound peer (2.2 step 3): in `delayed_requests` → add this peer to its announcers.
   If not, add an entry there. The new entries of one announcement form a batch (two, if a pending block misses
   some: those apart, since they are entered first, see the limits per peer below), and for each the node emits
   `DelayTxRequests(batch, inbound_tx_request_delay_millis)`: its clock counts whole seconds, so the transport
   keeps the time and calls the node back when the delay ended. The node then removes the batch's entries and
   handles each transaction, by steps 1 and 2, as if its announcers that are still connected announced it
   then, in the order they did, each as an outbound peer: the first is asked unless the transaction arrived
   or was requested meanwhile, and the others are its fallbacks. An entry is not renewed, so a peer that
   repeats its announcement does not put the request off. With `inbound_tx_request_delay_millis` zero an
   inbound peer is handled as an outbound one.

**Limits per peer.** A transaction that steps 2 and 3 would fetch from the announcer is held to two limits, the
node's policy, with go-ethereum's values as placeholders:

- `max_tx_requests_in_flight_per_peer` (256): while one peer is the asked peer of this many `in_flight` entries, an
  announcement of its own adds no more. A transaction it announces then waits in the peer's
  `waiting_tx_announces`, in the order it came to wait (announced or, from an inbound peer, its delay ended: one
  that joined an earlier delayed request passes those announced before it) and once however often it is
  announced, and is handled as if
  announced then once a request with the peer ends: when a `Txs` reply of the peer has been handled, and at the
  clock tick, which is where requests time out. While it waits, another peer that announces it is asked as if it
  did not wait: at once if outbound, after its delay if inbound (step 3).
  One that the peer is asked for or has a delayed request for by another way (a pending block misses it, a
  request moves to the peer as a fallback) waits no longer, and one the peer comes to be asked for is no
  longer delayed for it: it is remembered once.
- `max_tx_announces_tracked_per_peer` (4,096): the most transactions the node remembers a peer announced and has
  not been given, counting its requests in flight, those that wait, and the `delayed_requests` entries it is an
  announcer of, the first or a later one. One announced past it is ignored: the node fetches it when another peer announces it. Nothing
  else comes of it, and the peer is not disconnected. The limit is checked when the transaction is announced
  alone: one that passed it is asked for when its delay or its wait ends, whatever the count is by then.

Requests for copies missing from pending blocks (step 1, 4.5 step 5) and requests
moved to a fallback peer (E10) count toward both limits even though they can exceed
them. Handle missing copies first so they count against the room left for announcements.
So a peer can be the asked peer of more than 256 entries, but its announcements alone put at most 256 in
flight, and a peer that answers nothing has at most that many of them unanswered at a time, each for
`request_timeout`. What it announced beyond them waits in its queue, up to `max_tx_announces_tracked_per_peer` with
the requests, and is asked for 256 at a time as those time out. Another peer that announces one that waits is asked for it, as above.

### 4.4 `Txs(List[tx])` (response to `GetTxs` or `GetListedTxs`)

These are the node's checks. For RPC submissions the API has already verified the supplied
signatures independently. The node can reuse its admission decision for an exact retry of
a transaction in the pool. It returns `pool` and announces the transaction at the next head
change (E6) unless it is for one peer alone. A peer that refuses the transaction fetches it
again at every announcement.

Check a different authorization under the current policy. Keep a valid local copy. A valid
copy can replace a stale one without a price bump. If the new authorization does not fit,
keep the pooled copy. If this submission completes a pending block
that joins the current chain, report `included` immediately.

Per transaction (body + authorization). A copy in reply to `GetListedTxs` that is not signed by the keys of
the entry asked for is no reply: it is refused before any of these steps, with no penalty (the peer may be
answering an earlier `GetTxs` for that hash), and the request waits for its reply or its deadline (2.2 step 7).

1. Malformed or over the size limit → protocol violation (4.8).
2. **Stateless checks.** Refuse bodies that fail `TxBody::check`. Check the transfer list
   and amounts, the proposed policy or the alert level before reading the account.
   A transfer cannot pay its sender or name recipients out of order or more than once.
   Enforce the network price bounds (item 19), even for a pending block.
   The verifier supplies the local chain ID when it computes the hash.
3. **A pending block lists this copy** (`listed_by_pending`): its hash with the keys of its signatures
   (`tx_entry`, 2.0) → the block needs the copy whatever the head's state says of it, so its authorization is
   verified now, as in step 5. On success hold the signed copy in `held_for_pending`
   by entry unless `txs` already holds that entry, signed or proven (8.7). A failed
   check goes to E2. Policy checks wait for block execution. The block executes
   under the keys it lists, which its commitment covers (E4), so a block whose listed keys are not the
   account's fails its state validation on every node alike. A copy signed by other keys than any pending
   block lists, in reply to a request for any copy (`GetTxs`), is no copy of those blocks: it goes on to
   step 4 as any other, and while a pending block misses the transaction, its request moves to the next
   announcer, asked for the block's copy, which it may hold. The decoder enforces
   canonical ordering within each role. Execution checks the selected keys
   against the policies in force.
4. **State checks**, against the executor's `view` at the head. They read a few records and cost little, so they
   come before the authorization, which is not worth verifying on a transaction that cannot execute.
   They are one execution of the transaction at the head (`Executor::check_action_at_head`, item 34), in
   execution's order, and its first failure is the refusal:
   - **Nonce.** Below the account's nonce: expired (5.4) → refuse. Above it → refuse: an account has a single live
     transaction; the wallet sends the next one once this nonce is used.
   - **Authority and action rules.** Check the selected triplet or watcher
     threshold, required keys, pending changes and delays.
   - **Gas.** Use the same calculation as block execution (4.1) at the head's state.
     Every transaction fits within `block_gas_limit` on its own (item 33).
   - **Balance.** Require `gas × price`, plus the principal only for immediate
     payments. The wallet can retry once the sender is funded.
   - **Delayed fee cap.** The fee of a transfer that would wait and the sender's `waiting_fees` are
     together within the cap of the policy in force. The wallet can retry after a release.
   - **Replacement.** On the first competing offer at a head, recheck the pooled
     transaction. Reuse its bid or stale verdict only while the head hash matches. Apply the
     [action, base delay and fee comparison](ACCOUNT_TX_DESIGN.md#configurable-policy-replacement-in-the-pool)
     from item 34. The on-chain spacing rule applies only to a pending change.

   On refusal the node skips step 5 and caches no signature result for the offer.
   If the keys that signed it are at fault, the next announcer is asked (2.2 step 6).
5. **Authorization, then the pool → E1** (section 5.3). Unless step 3 verified it already:
   Look up `(tx_hash, H(authorization bytes))` in `valid_signatures` and `invalid_signatures`. On a miss, check the
   signatures against the body's hash with their supplied public keys. Cache the result.
   A hit reuses only the cryptographic result.
   - **Invalid → E2:** ask the next fallback announcer and apply the node's peer ban policy (4.8).
   - **Valid →** the node can reuse the signature check. Execution still checks the signing keys (4.1).

   The pool holds **one transaction per sender**, with the sender's next free nonce.
   A replacement must win the comparison in step 4 and fit within the byte limit
   after subtracting the old signed transaction's size. An exact fit succeeds. A
   larger replacement that exceeds the limit returns `POOL_FULL` (24) and leaves
   the incumbent in place. This size check also applies to a new authorization for
   a stale copy. No replacement evicts another sender.

   A successful replacement removes the old transaction from the pool. If the new
   transaction later fails, the node leaves the slot free. A fresh offer of the
   old transaction must pass admission again. Copies needed for blocks or mining
   candidates are kept separately (5.2).

   If a new sender needs room, its bid must be at least `last_evicted_price`
   (if set) and exceed every bid it displaces.
   Evict the lowest-paying entries first (E7). Refuse if those entries cannot
   free enough space.
6. **Pending blocks waiting for it** (after step 3): look up `waiting_on_tx[entry]`, the entry of this copy (its
   hash and the public keys that signed it): a block that lists the same body under other keys waits on.
   For each pending block there, remove the transaction from its missing set; a block with nothing missing left goes to step 9 of 4.5. This
   runs whatever the pool would say, and **before** the state checks of step 4: if one of those blocks joins the
   current chain, the transaction is included, and is neither pooled nor announced on its own.
7. **Forward** newly admitted transactions to pool peers that do not already know
   them (`TxAnnounce`, 2.2). Transactions held only for block validation travel
   with their block (2.5).
8. The producer picks up pool changes at the next template rebuild (6.5).

A refusal in step 4 or by the pool in step 5 is never a violation: the peer may be on another head.

### 4.5 `BlockAnnounce(header, tx_list)`

Steps in the agreed order (2.5), with the local work.

1. **Known:** in `headers` with its block stored or marked invalid, or in `pending_blocks` → ignore. If the block
   is pending, the peer is another source of its transactions: it is asked for those still missing with no
   request in flight, and is a fallback for those with one. So a block whose first request was given up does
   not wait to be forgotten. A block whose header alone is held (`HeaderOnly`) goes on: its list is checked
   (step 3) and its transactions are fetched if step 6 says so; its header is neither checked nor relayed again.
2. **Unknown parent** (not in `headers`) → don't store, don't relay. The header is checked for the proof of
   work of the target it carries itself (2.5 step 2); then fill the gap with `GetHeaders` to this peer
   (section 3). The target it must carry can't be checked without the ancestors. While the node syncs
   an interval from proofs it sends none: the peer is synced from when that sync ends (8.5, "One at a time").
3. **Parent marked invalid** → the block is invalid too, no penalty (the peer may not know): its header is
   stored marked invalid and relayed (step 6), and nothing more is done with it.
   **Cheap header checks**, no transaction needed. A failure of any of these → protocol violation (4.8), since an
   honest relayer makes the same checks before forwarding:
   - **Upgrade**: the ID of the parent header's height plus one (item 38). It comes first, since a block of
     another upgrade is judged by other rules, and a peer that follows them is no attacker: 3 points, not 16 (4.8);
   - **Work** rule: the target its ancestors prescribe, and the AuxPoW as that target's worth of work on this
     header (6.1). A block is never marked invalid for its AuxPoW: the hash does not cover it (item 23);
   - **height**: the parent header's plus one (item 37);
   - **timestamp**: greater than the parent header's and at most `MAX_BLOCK_TIMESTAMP` (6.3);
   - **Transaction count** must satisfy `len(tx_list) ≤ max_txs_per_block` independently of gas (4.1);
   - **Commitment** rule, including no hash twice. It is the last of these: it hashes the whole list, and none
     of the checks before it reads the entries (the size check takes only their count), so a peer pays for the
     proof of work before the node hashes its list.

   After the commitment and duplicate checks, reject a list with impossible signer counts (2.5).
   Mark this block invalid, with no peer penalty. Interval sync declines the interval before
   requesting its transactions if any entry fails the same check.

   A block that passes them all and is stamped more than `F` ahead of the local clock is dropped here, with no
   penalty and no invalid mark (6.3): being ahead of the clock excuses none of the checks above.
4. **Check the declared gas and available transactions.** Require `gas_used ≤ block_gas_limit`
   even if no bodies are available. Check each body already held, including its network price bounds.
   On failure, mark the block's header invalid (`status` in `headers`, with every header and block held that
   descends from it) and stop without penalizing the relayer. The header was relayed already (step 6, which
   comes before this one in the code: the checks of this step need the fetch decision).
5. **Missing transactions** lack both a signed copy for the listed keys in
   `pool`, `held_for_pending` or `txs` and a proven mark for those keys (8.7).
   → send `GetListedTxs` with their entries to the announcer and don't wait. `NotFound` → while pending
   blocks list the transaction under other keys too and miss the copy of another entry, ask the same peer for
   that entry, one entry it has not declined at a time (a request remembers the entries its peer declined);
   then ask another peer that announced the same block. A hash a reply names twice in its `NotFound` counts
   once. An invalid authorization in the reply → E2; the block stays pending
   until a valid authorization of that transaction arrives.
   - **Asking again** (*policy*). While an announced block lacks transactions, the node asks
     its announcers for them again each time `request_timeout_secs` have passed since the block arrived or
     since it last asked this way: the earliest announcer still connected, with the later ones as fallbacks.
     A transaction with a request in flight is not asked for twice: the announcers become its fallbacks.
     This goes on until the block validates or is forgotten (step 8). A peer's later announcement of the
     block (step 1) does not restart the count: a peer that repeats its announcement would otherwise keep
     the others from being asked.
   - Why: a peer forwards a block before it holds the transactions (step 6) and answers `NotFound` until it has
     fetched them. It never says when it has: it announces a transaction when it pools it, and the one that
     completes the block there joins the chain with it instead. A node whose other peers announce the block
     asks them (step 1). A node with one peer, or whose peers all forwarded early, would have nobody left to
     ask: the block and every block on it would stay pending until forgotten, and a header sync would then
     bring them. A node whose only peer keeps no pool, and so holds none of a block's transactions when it
     forwards it, would follow the chain in steps of six block intervals.
   - A block that came by a header sync is not asked for this way: its sync asks for it, within its window
     (3.5 step 4).
   - One tick asks again for at most `max_sync_txs_per_pass` transactions, the lowest block first and the first
     block whole, so that a chain of pending blocks does not fill the peer's send queue (2, "One message for
     many hashes"); the blocks left are asked for at the next tick.
   - What this adds to what peers can make the node send: for each announced pending block, one round of
     requests per `request_timeout_secs`, to that block's announcers only. A peer is the first announcer of at
     most `max_pending_blocks_per_peer` pending blocks, and each of them carries a proof of work. The round
     is not a bound on a peer's own doing: a peer that announces a pending block again is asked at once,
     every time, for the missing transactions that have no request in flight, and becomes a fallback for the
     rest (step 1). That is before any check of the header and whoever announced the block first.
6. **Store the header and relay the block now**, to every peer but those known to have it, once the checks
   of step 3 passed, the list's among them, and before any of its transactions is fetched or validated: `headers[block_hash]` with status
   `HeaderOnly` (or invalid, step 3) and the AuxPoW. What is relayed is the `BlockAnnounce`, with its list, if
   the node goes on to fetch the block as decided next, and otherwise a `HeaderAnnounce`, the header alone
   (2.5 step 6). A block announced again over a header the node holds keeps the AuxPoW stored with
   the header: the one sent with it again is not checked, and is not stored or relayed. Then decide whether to fetch: only a block whose chain has
   **at least the total work of the current chain** goes on to steps 4, 5 and 7. A block of a fork with less
   work stays a header. If the block has the work but its parent's transactions are neither stored nor being
   fetched (the fork grew from below the chain's work), the lists of the fork's headers are asked of this
   peer, lowest first, as in a sync (3.5 step 4). Ties are fetched: two tips of equal work are the common
   fork, and the node switches without a fetch when one of them is extended. A `HeaderAnnounce` goes through
   steps 1 to 3 without a list and through this step, where this peer is asked for the lists of the headers
   whenever their chain has the work.
7. **Pending** when stateless validation can't finish yet: a transaction is missing, or the parent is pending. Put it
   in `pending_blocks` (header, transaction list, missing set, announcers, `first_received`, and when its
   transactions were last asked for, step 5), and register it in
   `waiting_on_tx` (per missing transaction), `waiting_on_parent` (if the parent is pending) and `listed_by_pending`
   (every transaction it lists). A pending block is **never rejected**. Transactions fetched for it are held
   for its validation and enter the pool only if the pool rules admit them. A copy
   needed only by pending blocks stays in memory in `held_for_pending` (5.1).
8. **Forgetting a pending block**: on each new
   head and on a timer, drop every `pending_blocks` entry whose `first_received` is more than `N` block intervals ago
   (`N` *open*, 4.9), and unregister it from the `waiting_on_*` maps and `listed_by_pending`. Discard each
   signed copy in `held_for_pending` once no pending block lists it. Forgetting a block leaves the pool
   unchanged, so it cannot restore a replaced transaction. There is no penalty. If the block comes back,
   handle it as new.
   *Policy:* when `held_for_pending` holds more than `max_held_bytes` (4.9), pending blocks are forgotten the
   same way, with their descendants, until it fits: the deepest first, a block's depth being how many pending
   blocks lie between it and a stored block; among blocks as deep, the one first received earliest; then the
   lowest hash. Only blocks that list a held transaction are forgotten, alone or shared with others, which a
   block's own list shows at the cost of its length. That can be sooner than `N` block intervals (item 25); it bounds the memory peers can make the node use.
   - Why this order: a block whose parent is stored validates as soon as its transactions arrive, and one deeper
     waits on every pending block below it. Near the head, every candidate's parent is stored, so a block that has
     waited longest, likely stale, goes before a new head candidate.
   - Why only blocks that list held bytes: one that holds nothing would go without bringing the map down.
     Shared bytes count for every block that lists them, so a peer that makes its blocks share their bytes
     gains no shelter by it.
   - A header sync's blocks are forgotten like any other: the cap is a bound with no exception. A sync that
     loses one ends when a transaction list it asked for finds the parent gone (3.5 step 4), and the peer's next
     announcement starts another. Syncs fetch up to `max_blocks_in_flight_per_peer` blocks each at once, so the
     cap should fit what the expected number of syncing peers fetch, or their syncs lose their far ends.
   - The node checks the cap after each message, tick, local submission and own block.
     A template or candidate request that rebuilds the template also checks the cap,
     since dropping a pool transaction can leave its signed copy held for a pending block.
9. **Stateless validation completes** once the parent is stored and each entry is
   available in `pool`, `txs` or `held_for_pending` (step 5). Check the declared gas against the
   block limit and the Amount and Price rules over the whole block. If the node applies the block
   in step 10, it verifies the exact gas sum.
   - **Passed → E3:** write the block, its total work, index and any new bodies
     and entries in one batch. Remove the block from `pending_blocks` and `listed_by_pending`.
     Release its copies in `held_for_pending` and unblock its children in
     `waiting_on_parent[block_hash]`. Continue to step 10.
   - **Failed →** its header is marked invalid (step 4); drop it and its pending descendants, releasing their held transactions as in
     step 8; **no penalty** for the relayer.
10. **Fork choice and state validation**. The node follows the chain with the **most total work** among the
    stored chains that hold no block marked invalid and pass through the last block the finality windows
    decided (4.10) and the highest block the node can no longer revert (5.6): the sum, over its blocks, of the work each block's target represents, not the block count. Ties: stay on the current chain (after a switch that failed part of the way,
    the chain the node was on before it, 4.6 step 4). The head is the best stored block whenever fork choice ends,
    so the block just stored is the only one that can beat it, and the two are compared without a search of the
    stored blocks. If a block of its branch then fails during the switch, the answer of 4.6 step 4 is known
    without a search as well: the chain the node was on. Nothing else stored had more work, the failed block
    takes the block just stored with it, and a tie goes to the chain the node was on. The stored blocks are
    searched only at startup (E9), when the head is not yet known to be the best: a stop
    between storing a block and connecting it leaves a better one behind. For
    the block just stored:
    - **It extends the head** → state validation: `apply` (4.2). Valid → E4. Invalid →
      E8: mark it invalid; the head does not move.
    - **Its branch now has more work than the current chain** → switch to it (4.6).
    - **Otherwise** → it stays a stored side-branch block. Its nonces and balances are **not checked** now.
11. **New head** → E6 (pool) and a template rebuild (6.5). Mine only on the head, which is always fully
    validated.

**What is checked before forwarding:**

| Requirement | Before forwarding, to every peer |
|---|---|
| Parent's header held | yes |
| Work rules: the header checks (4.5 step 3) | yes |
| Commitment rule and transaction count within its limit | yes for a block relayed with its list; a header relayed alone carries none |
| Declared gas within the block gas limit | **no** |
| Price and Amount rules on the transactions already held | **no** |
| All listed entries held, signed or proven (8.7) | **no** |
| Price and Amount rules over the whole block | **no** |
| Nonce, Balance and Gas rules (the block was applied to the state) | **no** |

The node indexes stored side blocks by height and hash in memory, excluding those marked
state-invalid. It rebuilds the index on startup and updates it on storage, connection,
disconnection and invalidation. Fork choice does not consult this index. `spq_getForks`
reads the current head, current chain and up to 64 competing blocks in height then hash
order. Each block reference gives the height, hash and parent hash. The default interval
starts 19 heights below the head (or at genesis) and includes taller branches. An explicit
pair of inclusive bounds limits both lists to a range of at most 256 heights. The same
read reports whether the competing list was truncated and the closest competing height
on either side of the interval, if any.

### 4.6 Switching to a fork

A stored side branch reaches more total work than the current chain (4.5 step 10). Its blocks passed stateless
validation; their nonces and balances have not been looked at. With `F` the last common block:

1. Stop mining.
2. **Revert** the current chain's blocks from the head down to the one after `F`, newest first: `revert` (4.2) and E5
   for each. `accounts` is now the state after `F`.
3. **Apply** the branch's blocks from the one after `F` up to its head, oldest first: `apply` and E4 for each. This is
   their state validation.
4. **A block `X` fails** `apply` → E8: mark `X` and every stored descendant invalid. `accounts` is the state after
   `X`'s parent. **Run fork choice again over all stored chains** that hold no invalid block: the best one may be
   the applied part of the branch (stay there), the old chain, or a third branch. A tie goes to the old chain, not
   to where the failed switch left the node: the node stood on the old chain first, and only strictly more work
   moves it. If it is not where the node
   stands, move to it with this same procedure, from step 2 (revert to the common block, apply the rest; the old
   chain's blocks were valid on this state before, so they are valid again). A failure there repeats this step.
   It ends: every round marks at least one block invalid. In practice the answer is the old chain, known without
   looking at the stored chains, whenever the head was the best stored block before the switch (4.5 step 10); the
   other outcomes can arise only during startup fork choice (E9).
5. E6 once for the whole switch (returning transactions, pool revalidation, template). Nothing is announced: a
   block that was announced was relayed when its header was stored (4.5 step 6), and of the headers of a sync
   only the head it reaches is announced, once (3.6).

Notes:

- The cost is one `revert` or `apply` per block on the two sides of the fork. No signature is verified:
  every stored block's transactions were authorized when they arrived, and the verdict is kept.
- A branch that fails state validation costs the node one round of reverts and applies, once (the mark keeps it from
  being tried again), and costs its author more proof of work than the honest chain has since `F`.
- This is the order Bitcoin Core's `ActivateBestChain` uses: disconnect to the fork point, connect the new branch,
  and on a failure mark the block invalid and pick the best remaining chain.

### 4.7 Serving `GetTxs`, `GetListedTxs`, `GetBlockTxHashes`, `GetHeaders`

Serve `GetTxs` and `GetListedTxs` as in 2.3. For `GetBlockTxHashes`, read
`block_txs` and `pending_blocks` (2.4). See section 3 for `GetHeaders` and
`Headers`, 8.7 for `GetBodies` and 6.5 for a block the node mines.

### 4.8 Protocol violations and penalties

The actions:

- **Ignore:** drop the message; nothing else.
- **Disconnect:** close the TCP connection to the peer and free its slot. Don't dial it again for a
  `reconnect_backoff` (*policy*); it may connect in again later, within the inbound cap, unless its score refuses it.
- **Score** (*policy*). Each fault of a peer adds bad points to its IP. Once a minute every score is divided by 2,
  rounding down, and an entry at 0 is deleted from memory and from `peer_scores`. All are halved together, so no
  entry keeps a time, and time the node is down halves nothing.
- **Ban.** An IP at 3 points or more is refused new connections: inbound ones are refused and it is not dialed until
  halving brings the score below 3. The score is the ban list; there is no separate one. 16 points last 2 to 3
  minutes, 3 points up to 1 minute. The connection manager keeps the addresses of a banned IP and dials them when the
  ban ends.
- **One connection at a time.** A fault disconnects only the connection that committed it: at once for 3 points or
  more, and for 1-point faults once that connection's own points, halved with the scores, reach 3. Other connections
  from the same IP stay up, and meet the ban when they next connect.

| Event | Points | Source |
|---|---|---|
| Invalid authorization, on a transaction that passed the state checks or that a pending block lists | 16 | *policy* |
| `Headers` ending with less work than the `Handshake` claimed, but for a listing asked up to a block (2.5 step 2) | 16 | *policy* |
| Header failing PoW or its target, carrying the wrong height or timestamp, or not linked | 16 | *policy* |
| Transaction list not matching the commitment, repeating a hash, or over the size bound | 16 | *policy* |
| Malformed or oversized message; a message before the `Handshake`, or a second one | 16 | *policy* |
| `ProvenRanges` or `RangeDigests` asked for that does not hold | 16 | *policy* |
| Transaction failing a stateless admission check (4.4 step 2) | 16 | *policy* |
| Wrong network, a header with the ID of another upgrade, or no locator entry on our chain | 3 | *policy* |
| No `Headers` or `BlockTxHashes` reply within `request_timeout` of the request | 3 | *policy* (3.7) |
| No `Handshake` within `request_timeout` of the connection | 3 | *policy* (2.1) |
| A send queue the peer does not read | 3 | *policy* |
| Announced transaction not delivered within `request_timeout`, or answered `NotFound`: once per tick or reply | 1 | *policy* |
| A reply to no request: each request message is owed one reply, also after the node gave up on it | 1 | *policy* |
| A `BlockTxHashes` reply that lacks the list of a header the peer announced or listed, of a block too young to be pruned, while its chain still has the work (3.5 step 4): once per reply | 1 | *policy* |
| `Headers` asked up to a block the peer announced without its parent, ending without that block's header: at the peer's head, at a full reply of headers held already, or at a header below the header floor (3.8) | 1 | *policy* (2.5 step 2) |

The events that add no points:

| Event | Action | Source |
|---|---|---|
| Transaction not valid on our state (expired, a nonce ahead, balance not covered), not replacing, or pool full | Ignore: no penalty | the peer may be on another head |
| Block failing the Price or Amount rule on its transactions, or a state rule (Gas included) | Ignore: no penalty | the peer may have relayed it before validating (4.5) |
| Block with an unknown parent | Ignore, and `GetHeaders` | section 3 |
| Timestamp more than `F` ahead of the local clock | Ignore, never penalize | 6.3 |
| A body not asked for, in a `Bodies` that was | Ignore | 8.7 |
| A `Handshake` with a `nonce` the node sent on a connection it opened, or one on such a connection with a `nonce` the node sent on any | Disconnect both connections, no points: the address is the node's own | 2.1 |
| A `Handshake` with a `version` older than the next block's upgrade needs | Disconnect, no points: they would refuse every node of an address where one is outdated | 2.1 |
| Bytes after the key exchange that are no TLS record, or a record that does not decrypt | Disconnect, no points: anyone on the path can garble a record, and would have the node ban an honest peer | 1.4 |

### 4.9 Open questions from this section

- `N`: how many block intervals before a pending block is forgotten; a cap on pending blocks per peer.
- **Spam.** Should the node rate-limit peers whose transactions incur signature
  checks but fail verification or encounter a full pool?
- **Pool revalidation.** E6 revisits transactions from touched accounts and returning senders.
  After a disconnect, or when the next block follows another upgrade, it also revisits every
  sender in the pool. On any other forward step, should a change to a guardian or watcher
  trigger a check of every account that names it?
- **The signature scheme** (to change later). Every network accepts four schemes: SLH-DSA over BLAKE2s
  or over SHA-2, each at the 128s and 128f parameters. A scheme added later is a new rule, so an
  upgrade brings it (item 38). The authorization proofs verify all four (8.1). An account's
  keys may be of any scheme, so an account that adds a key of another scheme holds keys of
  several.
  All four rest on a hash function alone. Their tags in the encoding are 1 (SLH-DSA-SHA2-128s),
  2 (SLH-BLAKE2s-128s), 3 (SLH-BLAKE2s-128f) and 4 (SLH-DSA-SHA2-128f). Tag 0 is no scheme's, and bytes
  that carry it do not decode. Which of them the network keeps is open. For a
  [logical key](ACCOUNT_TX_DESIGN.md#logical-keys), the ledger selects the first
  safe slot, falling back to the first slot when all are unsafe.
  The upgrade in force at a block's height names the unsafe schemes (item 38). The
  launch rules name none.
  Each key contributes at most one signature within its role.
- `replace_bump`, and whether replacement is wanted at all.
- `reconnect_backoff` after a disconnect; disconnect vs a misbehavior counter for the *policy* rows of 4.8.
- Transactions held for validation are memory a peer can make the node use: at most the pending cap per peer × the
  transactions of a full block, for `N` block intervals, and at most `max_held_bytes` over all peers once each step
  is handled (*policy*, 4.5 step 8). Each pending block passed its PoW check before its transactions were
  requested, so the space costs the peer work. Reaching `max_held_bytes` forgets the deepest
  pending blocks first, then the oldest, a header sync's too (4.5 step 8, 3.5 step 4); the devnet's value is
  256 MiB. The number of blocks it can hold depends on scheme and signer
  counts. Bounding sync fetches by a share of the cap is open. Chains of pending
  blocks a peer stacks on its own go first. Among blocks on stored parents the oldest goes first, and that a peer
  can game: a forgotten block is not marked invalid, so a peer can announce its own blocks again to keep them
  newer, and time the crossing of the cap with one `Txs` reply, so older honest blocks go first. Such blocks
  rarely hold memory: an honest head candidate's transactions are almost always in the pool already. And the
  sweep does not charge held bytes to the peer that brought them: a peer that fills the cap within its pending
  limits, with blocks listing fresh transactions it alone has, can make the sweep forget other peers' pending
  blocks, a sync's included. What bounds that peer is the per-peer pending cap and the work each block
  costs. Charging the held bytes to the first announcer and forgetting the blocks of
  the peer holding the most is the stronger rule; *open*. Pending blocks keep living `N` block intervals,
  not one round trip followed by a request for the whole block as in Bitcoin Core; to revisit if the cap binds in
  practice.

---

### 4.10 Finality windows

A node with `finality` set in its configuration decides, block by block, never to leave the chain it follows.
Nothing of it is in a message: each node decides alone, from the times its own headers arrived and its blocks
were validated (`arrival` and the validated time, 5.1), and whether the nodes of a network agree is checked
outside the protocol. `D` (`delay_secs`) and `L` (`half_window_secs`) are the configuration's; `L` must be
more than twice `d`, a time within which two things hold. A header one node holds reaches every node: a
header is relayed whatever becomes of its block (2.5 step 6), but for one whose chain leaves the node's last
final block, which is dropped (3.8). That departure costs the windows nothing: once a node's window at a
block ended with the block final, every honest node has pinned there, since their pins are within `d` of
each other, and a rival chain that comes later cannot change a pin. And a chain one node validated is validated by
every node on which it has at least the work of the current chain: such a chain's transactions are fetched
(2.5 step 7), the node that validated it serves them, and a node that lacks them asks the block's announcers
again (4.5 step 5). The devnet sets `D` = 3,600 s and `L` = 60 s.

- **Decided blocks.** A block a window pinned is *pending* until its window ends, then *final* or *locked*.
  The decided blocks are on the current chain. `B` is the last of them, genesis at first. Fork choice takes
  no block whose chain does not pass through `B` (4.5 step 10), and the transactions of such a chain are not
  fetched (2.5 step 7); its headers are stored and relayed like any. When `B` moves, what the node was
  fetching of such a chain is dropped: the headers queued for their lists and the pending blocks at once,
  and a list already asked for when its reply comes, where it is not read. A peer of whose sync nothing
  is left then has it dropped, a paused listing that waited on pending blocks alone included, unless its listing of headers, judged by the last header it gave, still
  passes through `B`: that one goes on.
- **`F`.** `B` with the synced headers held on top of it through synced headers alone. A *child of `F`* is a
  live header whose parent is in `F`. A node that never synced and was never started again has `F` = `B`, and the children of `F` are the
  children of `B`. After a sync the blocks it fetched are in `F`, and the first live block on each branch is
  a child of `F`: one window decides the whole synced stretch.
- **One window at a time.** `a` is the least arrival time of a child of `F`: the time the first child's header
  arrived, unless the node's clock stepped back. The node need not hold the child's block, and a child it
  found invalid counts: headers reach every node, so the nodes open their windows within `d` of each other
  whatever is done with the transactions. The window starts at
  `s = a + D`, pins at `m = s + L` and ends at `e = m + L`. Only the window of the current `B` is open: when
  it pins, `B` moves, and the node waits for the `m` of the next.
- **Halt.** A window must start on a valid block. If at `s` the node had validated no child of `F` (the
  validated time, 5.1), the windows are *halted*: a live header came on `B`, or on the synced headers above
  it, and `D` later no valid block followed it: at `s` every child whose header came is a block the node
  found invalid, as one whose transactions do not apply to the state, or one it has not validated yet, as
  one whose transactions it does not hold. The header alone opens the window, since it has valid proof of
  work. A child validated after `s` does not lift the halt. Nothing more is pinned, `B` stays, and the
  node logs an error, then and at each start, and goes on following the work above `B`. The windows that
  pinned before are still decided at their `e`. What to do next is a person's decision.
- **The work on a block by headers** at a time `t`: the most total work of a header held on top of it, itself
  included, that had arrived by `t`. Headers count whether or not the node holds their blocks' transactions
  or found the blocks invalid: each cost its proof of work.
- **The validated work on a block** at a time `t`: the most total work of a block on top of it, itself
  included, that the node had validated by `t` (the validated time, 5.1) with every block down to it, and
  holds as valid. None if the node had not validated the block itself.

1. **At `m`** the node pins the child of `F` it is on: the first live block of the current chain above `B`.
   Fork choice chose it among validated blocks alone (4.5 step 10), so a node never pins a block it did not
   validate, and no head moves at a pin. `B` becomes that block; the synced blocks between are decided with
   it. The current chain can hold no live block above `B`, when it runs on synced blocks alone and the
   child the node validated is on another branch: the pin then waits, and the window keeps its times.
2. **At `e`**, or any time after, the node decides the pinned block from what it held at `s` and at `e`,
   which the arrival and validated times tell. The *candidate* `C` is the child of `F` with the most validated
   work on it at `s`, and `W` is that work. Only a child the node still holds as valid can be `C`: one found
   invalid since `s` has no validated work. Of children with the same validated work `C` is the one with
   the least hash; the others had that work at `e` too, so the window locks whichever it is, and the choice
   only names the reason. Every other child counts against it by headers, one with
   more work by headers at `s` whose block the node had not validated included. The pinned block is
   **final** if
   - no block is locked,
   - `C` is the pinned block, and
   - at `e` no chain from the window's `B`, or after a start from the last final block (step 5), that does not pass through `C` has work `W` or more by headers:
     neither on another child of `F` nor on a branch of synced headers alone.

   Otherwise it is **locked**, and so is every block decided after it. The node keeps why the pinned block of the first window that
   locked is locked, the first of these that holds: no child validated at `s` is held as valid any more, the one
   the window started on having been found invalid since; the pinned block is not `C` (with `C`);
   another child of `F` had the work (the one with the most, and of
   equals the one with the least hash); a branch of synced headers had it.

   The two sides are measured differently on purpose. `W` says how much work on `C` another node can follow,
   and a node follows only what it validated: were `W` to count headers, headers on `C` whose blocks nobody
   holds would raise it, a node shown a valid chain with less work than `W` and more than the validated
   work on `C` would pin that chain, and this node would still call `C` final. A chain against `C` counts
   by headers, since another node may stand on it before this one holds its blocks. The transactions of a
   chain with less work than the current one are never fetched (2.5 step 7), and the rule needs none: `W`
   is of the chain the node follows whenever the pinned block can be final.

   Equal work locks: fork choice stays where it is on a tie (4.5 step 10), so a node that saw the other
   chain first pinned that one. This departs from a rule that breaks ties by the block hash, which holds
   only where the pin is chosen by the hash too.
3. What the windows decided is one row, `chain_meta.finality` (5.1): `B`, the highest final block, the pinned block of the
   first window that locked with the reason, the `s` of a halt and the pending pins with their `s` and the block they count chains from. It is written when it changes and read at a start,
   where the open window's `a` is found again from the arrivals of the headers (step 5). A node run with
   `finality` unset keeps the row and follows the work, which can take it off `B`; with `finality` set
   again it then refuses to start, since nothing it decided holds of the chain it is on.

4. The windows are advanced with each tick, and before every fork choice (4.6):
   a pin that is due is made on the chain the node is on before a block can move it to a chain that leaves
   the pinned block, whether or not a tick came since `m`. Every pin that is due is made at once; of the
   windows that ended, one call decides at most 32 and the following calls the rest, with the same outcome, so a node
   whose process was suspended for long does not stall on one step.
5. **At a start** the node did not hear what competed with its blocks while it was stopped, so it pins and
   decides nothing on what it held, and treats it as it treats the blocks of a sync. The decided blocks stay
   decided: the node leaves none of them. The pending pins are dropped, and every header above the last final
   block, on side branches too, becomes synced, in storage too. The headers above `B` are then in `F`, and the
   first window opens with the first live header after the start, so the first pin is `D + L` after the start at
   the earliest. By then the node is taken to have synced with its peers. That window's block is decided against
   every chain from the last final block, not from `B` alone, and the blocks whose pins were dropped are final or
   locked with it. If the node stops again before that, the last final block is still the same one and so is the rule.
   - Had the headers stayed live, a node stopped on a block the network left would pin that block before it
     hears from a peer; and were it only to wait for its peers, its old block would still be the candidate of the
     open window, and the network's block would be locked.
   - Had a dropped pin been decided by itself, its `W` would be the work before the stop. A miner with a small
     part of the network's work could reach it in the time the node was stopped, and lock the node's blocks
     for good. The work on a block heard after the start is that of the whole chain.
   - A node that pinned a block the network left stays on it, and with no live block above `B` its pending
     blocks stay pending. It logs an error, once for each `B`, when a chain that leaves `B` has more work than
     its own and a header or a block of that chain comes, a pin stops the fetching of it, or the heaviest
     header held at a start is of it.
   - A halted node opens no window, so after a start the blocks whose pins were dropped stay pending until a
     person looks into the halt, or locked if a block was locked before.
   - This is so at every start, however short the stop: each one puts off the next final block by `D + 2L` or more.

Not done: lifting a lock or a halt, which is a person's decision; nothing reports the decided blocks outside the
node.

## 5. Transaction pool and storage

How a node stores transactions and blocks, what it keeps in memory, and how each event updates both.

Principles:

- **Only stored blocks give transactions a place on disk.** The node keeps unconfirmed
  submissions from RPC and peers in memory. A restart loses them. Clients should
  keep the signed transaction and retry it if it is still wanted and missing.
  The chain, account state and delayed release queue survive a restart.
- **The pool holds the transactions that are valid on the head's state**: verified, nonce equal to the account's
  nonce, balance covered; at most one per sender. They are the only candidates for the block the node builds.
  An included transaction leaves the pool. If the block later leaves the chain,
  the node can offer the signed copy it listed back to the pool (E6).
- **Replacement is local.** A displaced transaction loses its slot. An earlier mining
  candidate or another producer's block can still include it.
- **A transaction listed by a stored or pending block is kept, whatever the pool thinks of it.** Pool rules judge
  the current chain's state and decide what the node mines, never what it can validate: a competing branch spends
  the same nonces differently, and the node must still be able to switch to it.

### 5.1 DB tables (on disk)

A key-value store (RocksDB) with one table (column family) per row below, of byte keys in their order and byte
values. A number in a key is big-endian, so a table is in the order of its numbers. Writes of one event go in a
single atomic write: after a crash it is there whole or not at all, and no write is there without those before
it. The rows a write changes are worked out before the database gets them. The write is then one RocksDB batch,
synced before the node goes on.

Pool membership and pending blocks stay in memory. Every list entry in a stored
block has both a body and an entry for its signer keys, even after a crash, until pruning takes
the block's list (5.6).
A missing row breaks this invariant. The RPC service logs an error if a
body is missing and preserves its slot in the response. The format marker is checked when a
populated database is opened.

| Table | Key → value | Contents | Written on |
|---|---|---|---|
| `tx_bodies` | `tx_hash` → encoded body | One body shared by all copies on every fork. | Block storage (E3, 8.5) |
| `txs` | `tx_hash ‖ signer_keys_hash` → encoded authorization or proven mark | The two 32-byte hashes form a 64-byte key (item 35). A mark is `0xff` followed by the hash of the block the proven range starts after. An authorization starts with the sender count, always below `0xff`. | Block storage (E3, 8.5), signature replacement (8.7) and verified signatures after a reorg (E1) |
| `headers` | `block_hash` → `(header, height, total_work, status, arrival, validated time)` | Every header that passed the header checks and whose chain passed through the last final block when it came (3.8), current chain and side chains. `status`: header only (its block's transactions are not held), stored (the block passed stateless validation), or invalid (it or an ancestor failed stateless or state validation). `arrival`: the block's time on this node's clock and how the header came. The time is when the header was stored, and never before its parent's time: a block is stored only once its parent is held, so a block that came before its parent has the time the gap was filled. A header of an interval from proofs is stored only when the interval is committed (8.5): its time is when its page of headers came, and never before its parent's. The source is live (announced by a peer unasked with its parent held, or mined here) or synced (in reply to a request: a header sync, the filling of a gap, an interval from proofs; genesis). Both are set when the header is stored, and the block's transactions arriving later change neither, whether they come by a block's own fetch or with an interval from proofs. A start of a node with finality windows makes the source of every header above the last final block synced (4.10 step 5). The validated time is when the node held the block's transactions and the block passed stateless validation, on the same clock and never before the arrival; for a block of an interval from proofs it is when the interval is committed, and a header whose block never did has none. The finality windows read them (4.10). | A header stored before its block (4.5 step 6, 3.5 step 2); E3, E8, E9 |
| `aux_pows` | `block_hash` → `aux_pow` | The AuxPoW each block or header arrived with, in its one encoding (6.1), for relaying the block and serving its header. Genesis has none. | A header stored before its block (4.5 step 6, 3.5 step 2); E3 |
| `block_txs` | `block_hash` → `List[tx_entry]` | Ordered hashes and public keys for the block's copies (item 35). The node can recompute and serve the commitment after replacing signatures. | E3 |
| `tx_blocks` | `tx_hash ‖ block_hash ‖ position` → empty | Reverse index of `block_txs` with the zero-based `u32` position on each fork. | E3 |
| `main_chain` | `height` → `block_hash` | The current chain. | E4, E5 |
| `chain_meta` | key → value | `head` (hash, height, total work). `finality`: what the finality windows decided (4.10); absent on a node that has run none. `chain_proof`: the node's chain proof (8.4). `prune_floors`: how far the pruning pass got (5.6), three heights as little-endian `u64`s: the undo records' floor, the lists', and `bodies_end`, the one the lists' reaches with the range of the proven chain the pass is in; no row reads as height 1 for each. `prune_leftover`: what the pass has still to delete of the last block whose list it took (5.6): the block's hash, the position of the first entry left (a little-endian `u32`), then a `u32` count and each entry left, its hash with its keys as in `block_txs`; no row when nothing is left. | E4, E5; `finality` when a window pins, ends or halts (4.10); the chain proof when the proven chain changes (8.4 to 8.6); whichever of the floors and the leftover changed, with each pruning batch (5.6) |
| `accounts` | address → (balance, nonce, waiting fees, cancel count) | A 16-byte balance, an eight-byte nonce, 16 bytes of waiting fees and a four-byte cancel count (item 29). A missing row reads as zero for all four. | E4, E5 |
| `account_policy_states` | address → `AccountPolicyState` | Full policy and optional pending change. Missing selects the initial policy (item 31). | E4, E5 |
| `delayed_transfers` | `(release time, sequence number)` → `(tx hash, sender, requested at, cancel count, fee, records paid for, List[transfer])` | The queue of delayed transfers (4.2), written when a transfer comes to wait and read, deleted and rewritten by the release phase of a block (item 30), both when the node connects a block (`Executor::apply_block`). The key is 16 bytes, the release time then the sequence number, each a big-endian `u64`, so the order of the table is the order of the queue: by release time, then by the order the transfers were queued in. The row: the hash of the transaction that requested the transfer, its sender, the timestamp of the block that included the request as a `u64`, the sender's cancel count at the request as a `u32`, the fee the request paid in 16 bytes, the number of recipient records it paid to create in one byte, then the transfers as a transaction carries them (142 bytes for one recipient). More records paid for than transfers does not decode. Read in key order: the first row at or after a key. State after `chain_meta.head`, changed only together with the head. | E4, E5 |
| `delayed_meta` | `"next_sequence_number"` → big-endian `u64` | The sequence number the next queued transfer takes (4.2), the one row of the table. No row = 0, where the counter starts. State after `chain_meta.head`, changed only together with the head. | E4, E5 |
| `watcher_history` | watcher address → `WatcherState` | Current alert and up to 175 retained raises. Clearing keeps recent raises. See [watcher history](ACCOUNT_TX_DESIGN.md#watcher-history). | E4, E5 |
| `block_undo` | `block_hash` → `List[(state table, key, value before the block or absent)]`, in key order, one entry per row | The undo record of each block of the current chain (4.2): the state rows the block wrote, each as it was before the block. The state tables are `accounts`, `account_policy_states`, `delayed_transfers`, `delayed_meta` and `watcher_history`, so a key is an address, the 16 bytes of a queued transfer's key, or nothing for the one row of `delayed_meta`. On disk: a `u32` count, then per entry the table's tag byte (0 for `accounts`, 1 for `account_policy_states`, 2 for `delayed_transfers`, 3 for `delayed_meta`, 4 for `watcher_history`), the key, and a byte that is 0 for a row that was absent or 1 followed by the length-prefixed row, which for `delayed_meta` is the counter as 8 little-endian bytes. An unknown tag, entries out of key order, a repeated entry and an entry marked as a row that existed whose value is the one an absent row reads as (an empty account, a zero counter or an empty watcher row) do not decode. Written when the block is connected, deleted when it is disconnected or when the node's retention no longer keeps it (5.6); a side-chain block has none. | E4, E5, the pruning pass (5.6) |
| `block_releases` | `block_hash` → `List[(tx_hash, effect, release time if rescheduled)]` | Each row examined in order, including reschedules. The local row holds a `u32` count, then each 32-byte hash and its effect (0 released, 1 rescheduled, 2 dropped as canceled, 3 dropped for insufficient funds). A reschedule adds its new `u64` deadline. The queue holds the sender only while the transfer waits. Write on connect and delete on disconnect with the undo record for each canonical block above genesis. | E4, E5 |
| `transfer_status` | `(tx_hash, block_hash)` → `requested(release time)` or `examined(effect, release time if rescheduled)` | The status index (`ACCOUNT_TX_DESIGN.md`, 4.4): what each block of the current chain did with the delayed transfer `tx_hash` requested. The request entry holds only the initial release time. Each examination records its effect. Reading entries by canonical height gives the latest schedule and any final outcome. A cancellation appears here only when the release phase drops the transfer. A local table, not state. On disk the key is the transaction's hash then the block's hash, so that one transfer's entries are one range. Written when the block is connected, deleted when it is disconnected, with the undo record: the revert deletes the entry of each of the block's transactions and of each transfer its `block_releases` row names, and a hash the block has none for deletes nothing. Every block of the current chain above genesis has its entries. | E4, E5 |
| `peer_scores` | IP → score (one byte) | Bad points, which are the ban list (4.8). No row holds 0. | A fault of a peer (added to); the halving at the clock tick (halved, deleted) |
| `proven_ranges` | `after` (block hash) → `(last, last_height, num_txs, num_entries, digest)` | Fast sync (8.4): each range of the proven chain, keyed by the block before it. Ranges chain from genesis. | when the proven chain changes (8.4 to 8.6) |

Each block write, including during fast sync, indexes positions in the same
batch as its transaction list. Status reads select the pair on the current
chain without loading the list. On a reorganization the canonical choice
can change without rewriting the index.

- **A reorg** (E6): a transaction from a block that left the chain is offered to the pool only if no block of the new
  current chain includes it.

A transaction included in a block of the current chain is deleted only by a node whose retention
says so (5.6), as a pruned devnet node's does, and one in a side-chain block alone goes with that
block, by the same retention. A `txs` entry is needed as long as any stored block lists that hash
with those keys. The body is needed as long as any stored block lists the hash.

### 5.2 In-memory maps (caches)

**The state** (the executor, 4.2):

| Map | Key → value | Rebuilt from | Bound |
|---|---|---|---|
| account cache | address → the account's record at the current head | account writes on block connection and disconnection | *policy:* up to `account_cache_size` records, oldest write evicted first |

**Managing the data** (transactions, blocks, peers):

| Map | Key → value | Rebuilt from | Bound |
|---|---|---|---|
| `pool` | `tx_hash` → `PoolEntry` (below) | Starts empty | `max_pool_bytes` of encoded transactions (*policy*, 256 MiB by default), one transaction per sender |
| `by_sender` | sender → its pool transaction (one) | `pool` | same as `pool` |
| `by_price` | Hashes, lowest price first, then newest `first_seen`, then highest hash: eviction takes them in this order (E7), a block in the reverse (6.2) | `pool` | same as `pool` |
| `last_evicted_price` | Bid of the last transaction evicted for lack of room | none, empty on restart | — |
| `returning` | `List[tx_entry]` from disconnected blocks, including the keys each one listed | nothing | one reorg |
| `touched` | `{address}`: accounts a just-applied or just-reverted block changed (senders, recipients, reward address), waiting for E6 | nothing | one head change |
| `submitted_since_head_change` | `{tx_hash}`: local submissions for all pool peers, exact retries included, waiting for E6 | nothing | the transactions of `pool`, and those included since the last head change |
| `valid_signatures`, `invalid_signatures` | `(tx_hash, H(authorization bytes))` in the set matching the verification result | nothing (pure caches) | each holds up to `invalid_cache_size` entries, oldest insertion evicted first |
| `pending_blocks` | `block_hash` → (header, transaction list, missing transactions, announcers, `first_received`) | nothing (memory only) | forgotten after `N` block intervals; cap per peer (4.9) |
| `waiting_on_tx` | `tx_entry` → {pending `block_hash`}: the blocks that miss the copy of that entry | `pending_blocks` | with `pending_blocks` |
| `waiting_on_parent` | pending parent `block_hash` → {child `block_hash`} | `pending_blocks` | with `pending_blocks` |
| `listed_by_pending` | `tx_hash` → {pending `block_hash` → `tx_entry`}: every transaction a pending block lists, missing or held, with the keys each block lists it with | `pending_blocks` | with `pending_blocks` |
| `held_for_pending` | `tx_entry` → body + authorization: the authorized copies a pending block lists that neither `pool` nor `txs` holds, by the keys of their signatures (4.4 step 3, 4.5 step 7) | nothing (memory only; lost on restart with the blocks) | until the pool or a stored block takes it (E1, E3), or no pending block lists it (4.5 step 8); at most `max_held_bytes` once each step is handled (4.5 step 8, 4.9) |
| `in_flight` | `tx_hash` → (asked peer, fallback announcers, deadline, the entry asked for or any copy, the entries the asked peer declined) | nothing | request timeout |
| `delayed_requests` | `tx_hash` → inbound announcers not asked yet, first announcer first, by batch (4.3 step 3) | nothing | `inbound_tx_request_delay_millis` after the first of them announced |
| `held_announces` | peer → the hashes it announced while new (2.2), at most `max_tx_announces_tracked_per_peer` | nothing | the end of the peer's wait |
| `waiting_tx_announces` | peer → transactions it announced that wait for a request with it to end, in the order they came to wait (4.3, limits per peer) | nothing | until its turn comes, when it is asked for unless it arrived or is in flight by then, or until the peer disconnects; its own announcements leave at most `max_tx_announces_tracked_per_peer` with its requests, which the requests made whatever the limits (4.3) can pass |
| `known_inventory` | peer → recent transaction/block hashes it has or was sent | nothing | small LRU per peer; a transaction is forgotten for every peer when it leaves the pool without a block, when a reorg takes it off the chain, or when the head's state refuses a peer's copy for the keys that signed it, so that a copy signed again by other keys is announced |

**Producing the next block** (section 6):

| Map | Key → value | Rebuilt from | Bound |
|---|---|---|---|
| `template` | the next block: an ordered `List[tx_entry]` of transactions chosen from `pool`, each with the keys of its pool copy (6.2; this order is what the Merkle root commits to, 6.1), plus the header fields | `pool`, head | replaced on every rebuild (6.5) |
| `candidate_txs` | Transaction hash and signer keys → signed transaction kept for a mining candidate (6.5). Only the producer uses these copies. | nothing (memory only) | until the last candidate that lists each transaction is forgotten (6.8) |

The transaction ID excludes signatures. A verdict can be reused only when the authorization
digest also matches, so another signed copy of the same body gets a separate check.

**`last_evicted_price`.** While the pool is full, a new sender must match or exceed the
last evicted price and strictly outbid every entry displaced (E7). Clear the price once
the pool falls below its limit or the node restarts.

`PoolEntry`:

| Field | Value |
|---|---|
| `transaction` | Signed transaction, including the sender and price |
| `size_bytes` | body + authorization |
| `first_seen` | local time |
| `checked_bid` | optional head hash with the pooled transaction's bid, or a stale verdict for that head |

**Checking pool transactions in a block.** The pool holds one transaction per sender.
A block may include several from the same account (4.1). A payment that passes admission
can fail after the release phase spends its sender's balance. A policy change or watcher
alert can also affect a later transaction. The producer executes the transactions in order
at the candidate timestamp to determine which pass and fit (6.2).

### 5.3 Events and updates

**E1. A transaction arrives and its signature verifies** (4.4). A verified copy
offered again starts at step 3. For a local submission outside the pool, reuse a
held copy only if the keys match. An announcement by hash can use any signed copy
(4.3). A reverted block supplies its listed copy (E6).

1. After processing a reply, ask the next fallback announcer if a pending block
   still needs a different copy (4.4 step 3), or if the head's state refuses this one
   for the keys that signed it (E10). Otherwise remove the `in_flight` entry.
2. **Held for validation.** A verified copy replaces its own proven mark only
   if no block on the current chain includes the transaction hash (8.7).
   If a pending block lists the entry and `txs` lacks it, hold the copy in
   `held_for_pending`.
   Remove it from the missing sets of blocks in `waiting_on_tx[entry]`. A
   block with nothing missing goes to 4.5 step 9. If the transaction is now
   included, skip the steps below.
3. Check the transaction against the state at the head (4.4 steps 4 and 5).
   A pooled copy can have different signers from a stored copy. If a copy
   offered on announcement fails a policy rule, fetch the announced copy
   (4.3 step 1).
4. **Pool.** Check capacity (4.4 step 5). Remove displaced or evicted entries.
   Keep signed copies needed by pending blocks or issued mining candidates in
   `held_for_pending` or `candidate_txs`, and remove each from `submitted_since_head_change`.
   This also applies to expiry, failed simulation and replacement of a stale authorization.
   Update `pool`, `by_sender` and `by_price`. Remove the admitted copy from `held_for_pending`.
5. Announce the admitted transaction to pool peers that do not know it (2.2).
   Add a local submission that is now in the pool, whether or not it was there before, to
   `submitted_since_head_change`, unless it is announced to one peer alone.
   Returning transactions follow E6.

**E2. A transaction arrives and its signature does not verify** (4.4).

1. Record a failed check for `(tx_hash, H(authorization bytes))` in `invalid_signatures`.
2. *Policy* (4.8): DB: add 16 to `peer_scores[peer IP]`; disconnect.
3. `in_flight`: ask the next fallback announcer, if any.
4. A pending block needing this transaction stays pending until a valid signature arrives.

**E3. A block passes stateless validation** on any branch (4.5 step 9).
Its state is checked when the block connects.

1. `PutBlock` writes the header, in place of the one `PutHeader` wrote when the header
   passed its checks (4.5 step 6), with the AuxPoW, `block_txs`, the positions in
   `tx_blocks` and all new bodies and entries in one atomic batch. Reuse each
   stored entry, signed or proven. For a new entry take the listed copy from
   `pool`, `held_for_pending` or `candidate_txs`. A pending sibling listing the
   same entry can now use it from storage. Proof sync uses the same operation
   and can supply a proven mark (8.5).
2. Neither the pool nor `accounts` changes: a block affects them only when it joins the current chain (E4).

**E4. A block is connected to the current chain at height `h`** (it extends the head; during a switch, once per block
of the new branch, oldest first).

1. `apply_block` runs the release phase and then each body under the keys
   listed by this block (4.2, item 34). An invalid block goes to E8 instead.
2. DB, one write batch: `main_chain[h] = block_hash`; `chain_meta.head`; the state rows the block changed, of every state table (4.2); `block_undo[block_hash]`;
   `block_releases[block_hash]`, the hashes and effects of all rows its release phase examined;
   `transfer_status[(tx_hash, block_hash)]` for each transfer that waits it requested and each row its release phase examined.
   Connecting a block leaves its transaction bodies and entries unchanged.
3. Remove included transactions from `pool`, `by_sender` and `by_price`.
   Keep displaced copies needed by pending blocks or issued mining candidates as in E1 step 4.
4. `touched`: add the block's senders, recipients and reward address.
5. `NodeMetrics` counts the outcomes of the block's release phase (item 30) by effect. A block of an interval
   synced from proofs (8.5) is counted the same way.

**E5. A block is disconnected from the current chain at height `h`** (a switch, once per block of the old branch,
newest first).

1. Executor: `revert(block, block_undo[block_hash])` (4.2).
2. DB, one write batch: delete `main_chain[h]`; `chain_meta.head`; the state rows the revert changed, of every state table; delete `block_undo[block_hash]`,
   `block_releases[block_hash]`, and `transfer_status[(tx_hash, block_hash)]` of
   each of its transactions and of each transfer that row names. The block, its
   bodies, entries and index stay in storage.
3. Add the block's `tx_entry` list to `returning` and its senders, recipients
   and reward address to `touched`.

**E6. The head changed** (after one E4, or after a whole switch of E5s and E4s, 4.6).

1. **Recheck affected transactions** at the new head (4.4 steps 4 and 5). Recheck pool
   entries of accounts in `touched` and senders of transactions in `returning`. After
   a revert, recheck the entire pool because a recipient may have lost its record,
   increasing the gas a sender must cover. Recheck it too when the block after the new
   head follows another upgrade than the block after the previous one: another slot of
   a key may have to sign (item 38). Remove invalid entries. Preserve copies needed by
   pending blocks and mining candidates as in E1.

   For a transaction absent from the new chain and pool, offer the signed
   copy the reverted block listed. Skip proven entries even when a different
   signed copy exists (8.7). A valid incumbent keeps its slot unless the
   returning transaction wins the replacement comparison. Reuse the verified
   signatures without another announcement.
2. Clear `touched` and `returning`.
3. **Age.** Drop pool transactions older than `pool_tx_ttl` by `first_seen` (*policy*, an hour by default).
   Other producers can still include them until the nonce expires (5.4).
4. Pool below its limit again → clear `last_evicted_price` (*policy*).
5. Producing: rebuild the `template` on the new head (6.5).
6. **Announce submissions once more.** At a new head, announce to every pool peer the transactions of
   `submitted_since_head_change` that are still in the pool, and clear the set. A peer that was a block behind
   may have refused one before, for example because its nonce was ahead. A failed switch, which changes no
   head, keeps the set.

**E7. The pool is over its limit.**

1. Pop the first of `by_price`: the lowest bid, and among equal ones the newest.
2. Set `last_evicted_price` to its signed price.
3. Remove it from `pool`, `by_sender` and `by_price`, preserving copies as in E1.

**E8. A block fails state validation** (`apply` reported it invalid: 4.5 step 10 or 4.6 step 4).

1. DB: set `status` = failed state validation in `headers` for the block and for every stored descendant. The verdict
   is permanent: it depends only on the block and its ancestors.
2. Drop its pending descendants (4.5 step 8).
3. Fork choice ignores marked blocks from now on. No peer is penalized.
4. Log the block and the failure as an error: the DB does not keep the reason, which may be the node's own
   broken state.

**E9. Restart.**

1. Load the headers and scan `main_chain` once in height order. The entries must form a
   continuous chain from genesis to the height, hash and total work in `chain_meta.head`. A gap or
   mismatch stops startup before any genesis writes. Initialize genesis only when the head,
   headers and height index are all absent. Compare the stored genesis hash with the one computed from
   the node's configuration and launch rules (6.6). A mismatch stops startup and reports both hashes.
   Once they match, check every stored header, including those on side branches, for the `upgrade_id`
   of its height (item 38). A mismatch stops startup before any writes and reports the lowest such
   height and both IDs. Recover proof progress using the loaded index.
2. **State:** nothing to rebuild. Table `accounts` is the state after the head, since E4 and E5 write both in one
   batch; a crash in the middle of a fork switch leaves the head and the state at the same intermediate block, and
   fork choice continues from there. The account cache starts empty and fills as blocks are connected or disconnected.
3. Start with an empty pool. There is no snapshot or peer replay on startup.
   The node can learn the transactions again from submissions, announcements or blocks.
4. Load `peer_scores`; the first halving is one minute after the start. Whether an IP is banned is read from them
   at each dial and each accepted connection, so a banned address is not dialed after a restart either (4.8).
5. With finality windows, drop the pending pins and make the headers above the last final block synced (4.10
   step 5).
   Run fork choice (4.5 step 10) from the stored head before serving requests. Search all stored branches
   again after each failed switch. Run E6 once for the final head, even if it did not change, so the node
   publishes its head and builds its template without waiting for another block.
6. Other maps in 5.2 start empty. Pending blocks and their holds were in memory.
   All stored branches retain their bodies and listed entries (E3), except for what the
   node pruned (5.6).

**E10. Announcements and requests** (section 2).

- On `TxAnnounce`, record the hash in the peer's `known_inventory` and apply 4.3.
  Add the peer as a fallback for an outstanding request. Otherwise request any
  missing copy after the applicable inbound delay.
- On `NotFound`, ask the same peer for a different entry a pending block needs, if any
  remain that it has not declined. Otherwise, as on timeout or when the head's state refuses the copy
  for the keys that signed it, try the next fallback (2.2 steps 6 and 7). With no fallback, drop the
  request.
  If an announced pending block still lacks the transaction, ask the block's announcers
  again every `request_timeout_secs` (4.5 step 5).
- A peer announces a block that is pending here, or lists its header in a sync: it is asked for the block's
  missing transactions that have no `in_flight` entry, and becomes a fallback for those that have one.

### 5.4 Expired transactions and reorgs

A transaction is **expired** on a chain once that chain includes a transaction of its sender with the same nonce:
itself or another one. There is no other expiry. Expiry is therefore per chain, and a reorg can expire a live
transaction or revive an expired one. Take `T` = (sender `A`, nonce `n`). The table
assumes a reverted block's entry is signed. E6 skips proven entries (8.7).

| Before the switch | On the new chain | What the node does |
|---|---|---|
| `T` in the pool | a block includes another transaction of `A` with nonce `n` | `T` expires: dropped in E6 step 1 (`A` is in `touched`) |
| `T` in the pool | a block includes `T` | `T` leaves the pool (E4); its data stays with the block |
| `T` in a reverted block | nonce `n` of `A` is free | Offer the listed signed copy under normal admission and replacement rules (E6 step 1). Skip a proven entry (8.7). |
| `T` in a reverted block | a block includes another transaction of `A` with nonce `n` | `T` is expired here: refused in E6 step 1. Its data stays with the reverted block, which is now a side-chain block; a switch back applies that block as it is |
| `T` in a reverted block, and earlier transactions of `A` in other reverted blocks | none of them included | the one with `A`'s nonce returns to the pool. `T` and the others are ahead of `A`'s nonce: not kept as live, though their data stays with the reverted blocks. The wallet sends them again in turn: a node that still holds the data places such a transaction from its announcement alone (E10) |
| `T` was dropped from the pool as expired, because a block included `T'` = (`A`, `n`); that block is reverted | nonce `n` of `A` is free | `T` is gone from this node. `T'` returns and takes the nonce, so the slot is not left empty |
| `T` in the pool or in a reverted block; the transfer that funded `A` was in a reverted block | the funding is not included (yet) | `T` is not expired, but `A` cannot pay for it now: dropped by the Balance check (E6). It comes back when it is submitted or announced again: fetched like a new one if it was only in the pool, and placed from the stored data if a reverted block still holds it (E10) |

- **Nothing here affects validity.** Whether a block is valid never depends on the pool; these rows only decide what
  this node can put in its next block.
- **Reusing signatures.** A reverted block keeps its entries. Returning a signed
  copy needs no fetch or signature check. A proven entry needs verified signatures
  before it can enter the pool (E1).
- **Expired bids leave the pool.** The node keeps a copy only while a stored or
  pending block or an outstanding mining candidate needs it. If a reorg frees
  the nonce in the sixth row, it brings back `T'`.
- **Returned transactions are not announced again**, but for a submission waiting for E6 step 6. A node that never
  held one learns it through a block, or from the wallet submitting it again.
- **Expiry is only as final as the block that used the nonce.** A wallet replaces or cancels `T` by getting another
  transaction with nonce `n` included; until that block is buried, a competing branch may still include `T`.
- An announced or fetched transaction that is already expired on our chain is refused by the pool with no penalty
  (4.4 step 4): the peer may be on another head.

### 5.5 Open questions

- Sizes of the `valid_signatures`, `invalid_signatures` and `known_inventory` caches; the request timeout.
- A local hash of `accounts` in the logs, per block, so that two operators can compare states when debugging. Not
  part of the protocol.
- The maturity rule for templates.
- The size of a signature. It sets the cost of everything here that moves or stores transactions: relay, the
  pool's byte limit, and full history (up to 12 sender and 6 guardian signatures per transaction).
- *Implementation:* the in-memory chain index (`ChainIndex` in `starknet-pq-p2p`) holds every stored header, about
  300 bytes per block, and a restart reads the whole `headers` table to rebuild it. Options: keep only
  `(parent, height, total_work)` per block and read headers from the store, or window the index near the head.

### 5.6 Pruning by depth

A node deletes what its retention no longer keeps of the blocks behind its head
(`NodeConfig::retention`, the `retention` and `pruning` modules of `starknet-pq-p2p`). It is the
node's own choice and no rule of the network: its blocks and its state are the same whatever it
keeps, and only what it can serve and how deep a reorg it can follow differ.

**The finality depth** is the number of blocks after which the node takes a block as final for what
it keeps: twice the time finality takes, `D + 2L` of the node's finality windows (4.10), over the
network's block interval, rounded up (`finality_depth`). On the devnet and the testnet
`ChainParams::finality_depth` computes it from the constants `FINALITY_DELAY_SECS` and
`FINALITY_HALF_WINDOW_SECS`, which no command line changes: 7,440 seconds, 372 blocks of 20 seconds.

**What a node keeps.** Three numbers of blocks, each a count of the newest blocks or all of
them. A command line gives each number as a time, in seconds, which the node
turns into blocks once, over the network's block interval and rounded up (`blocks_in`). The pass
counts blocks under the head and reads no clock: deleting by the clock would empty a node whose
chain stopped. Undo records go by their number alone. Signatures and bodies also stay for as long as
no range of the proven chain covers their block (8.4), whatever the numbers: on a network
that never had a prover, a node deletes neither of a block of the current chain.

| Value | What stays for that many of the newest blocks |
|---|---|
| signatures | the transactions' signatures |
| undo | the blocks' undo records (`block_undo`), and the side-chain blocks at their heights |
| bodies | the blocks' transaction lists (`block_txs`), their entries in `tx_blocks`, and the transactions' rows: the entry of `txs` each block lists, with its signatures or the mark of a proof, and the body in `tx_bodies` |

`Retention::new` refuses values that do not go together: undo records and signatures are kept
for at least the finality depth; bodies for at least as long as undo records, since reverting a
block reads its list, and as signatures. Three presets:

| Preset | Signatures | Undo | Bodies |
|---|---|---|---|
| pruned | finality depth | finality depth | finality depth |
| archive | finality depth | 30 days of blocks, or the finality depth where that is more | all |
| full archive | all | all | all |

An archive node keeps the undo records of 30 days (`ARCHIVE_UNDO_SECS`), so that it can still
follow a deep reorg if a fault of finality ever forces one.

The devnet node takes the presets, each value and the bound of a batch from its command line
(`docs/DEVNET.md`). With no preset there it is an archive node, so that nodes started with no flag
can sync from each other. It refuses to keep every body on a database an earlier run deleted some
from, since it could not serve them, and to keep every undo record on one that lost some, since it
could not revert those blocks (`DeletedEarlier`). A prover's node (`spq-prover prove`)
is a full archive unless given another preset, and refuses one that deletes bodies: its prover may
go back to an earlier chain proof, or to genesis, and prove every block after it again (8.6).

**The pass.** On each tick the node deletes one batch, in a write of its own
(`Node::prune_by_depth_tick`). `chain_meta.prune_floors` holds two floors, one for undo records and
one for bodies: every block of the current chain below a floor, but genesis, lost its undo record,
or its list of transactions. With them it holds the height the bodies' floor is to reach
(`bodies_end`, next). A batch goes up from the lower floor that has work, block by block of
the current chain, to the first height each kind still keeps under the head, and then over the
side-chain blocks. The head block always stays. On a node with finality windows so do the first live
block of the current chain above the last decided one (4.10) and every block above it, whatever
their number: where blocks come faster than the interval, or the windows are halted, more blocks
than the finality depth can be undecided. The synced blocks below that live block go by the number
alone though nothing decided them, and so does every synced block while there is no such live block,
so that a pruned node that syncs a long chain need not store it whole first. An entry of `txs` stays
while another stored block lists the transaction with the same keys, and a body while another stored
block lists the transaction.

**The bodies of a range go together.** The proven chain reads the lists of a range's blocks when it
extends by the range (8.4) and when it replaces the range's signatures (8.7), and a reorg into a range
drops the whole of it (8.6), after which a range over its first blocks is proven anew. So the pass
takes the bodies of a range only once every block of it is past the bodies' number and below the
first undecided block, and commits to the whole range before it takes the first: `bodies_end`, one
above the range's last block, moves in the write that starts the range, and from then on no reorg
reaches the range (below). The proven chain therefore starts at a range end at or above the last
pruned block, where only its own rows are read: the ranges, their digests and the chain proof, which
the pass never deletes. A batch commits to a range only when it gets to its first block.

**Side-chain blocks.** A block off the current chain below the undo records' floor is in no chain the
node can follow any more (below), and no proof ever covers it, so it waits for none and for no
bodies' number. What is left of a batch after the current chain goes to those, the lowest first: the
block's list, its entries of `tx_blocks`, and the rows no other stored block lists. So a transaction
that a lost block shares with the one that won loses its rows with the last of the two. The headers stay, with their status and times, so the finality windows (4.10) decide the same.
So an archive node, which keeps every body of the current chain, keeps a side-chain block for 30
days, and a node that keeps every undo record, as a full archive does, keeps it for ever. The node
holds in memory which side-chain blocks the pass has yet to look at
(`ChainIndex::unpruned_side_blocks`): at a start all that were ever stored, so a node that starts to
prune, or whose side-chain block was stored below the floor, catches up, and one whose list is gone costs one of a batch, once a run. Where a pending block
lists a copy that a batch deletes, the node holds that copy in memory for it, as one that arrived
(4.5 step 8). If what the batch deletes is a proven mark (8.7), which has no signature to hold, the node
forgets the pending block, as past the held-bytes cap: fetched again, the block asks for a signed copy.

**A batch stops inside a block.** A batch takes at most `NodeConfig::prune_batch_txs` transactions,
a block that gives none counting for one, so no batch takes more entries of lists than the bound,
whatever a block holds. An undo record goes whole with its block, whatever its size.
A block's undo record and its list go with the first piece, and the bodies' floor moves past the
block in that write: from then on the block reads as pruned to everything that reads a block,
though the transactions no batch got to yet keep their rows and their entries in `tx_blocks`. Those
entries are stored as `chain_meta.prune_leftover` in the same write, and the next batch the node
runs starts with them, whatever it keeps by then; a node started again with a retention that
deletes nothing by depth runs none, and they stay. Each write deletes rows and stores whichever of the floors and the
leftover changed with them, so a node that stops between two pieces of a block goes on where it stopped:
no row is deleted twice and none is left.

**The bound.** A tick comes each second, so the bound is both the most transactions one batch
deletes, holding the node's loop, and the most the node deletes a second. It counts the
transactions deleted alone: an undo record goes whole, a block's for one of the bound where the
block gives no transaction, and a batch also writes again what it leaves of the block it stops inside, and reads the list
of each other stored block that lists a transaction it takes, work that grows with the block and
with the forks stored. It is `PRUNE_TXS_PER_BATCH`, 384,
unless the node is given another. Such a batch held the loop for about 5 ms on a virtual machine with
4 virtual CPUs, on a database of 450 MiB. A node that prunes refuses a
bound below what its chain's full blocks add each second (`max_txs_per_block` over
`block_interval_secs`, rounded up; `ConfigError::PruneBatchTxs`), with which it would fall behind
without end. Blocks of 4,096 transactions 20 seconds apart add 205 a second, a little over half the
384. A node that starts to prune a chain it kept whole catches up a batch a tick.

**No reorg below what was pruned.** Reverting a block reads its undo record and its list, so the
block just below the higher of the undo records' floor and `bodies_end` is the highest the node can no
longer revert, as are all below it. The node follows no chain that leaves it (`ChainIndex::passes_follow_floor`), as none
that leaves the last decided block (4.10): fork choice does not take such a chain (4.5 step 10), at a
start neither, its transactions are not fetched, and what was being fetched of it is dropped when the
floors move. Its headers are stored and relayed. On a node with finality windows this matters only for
synced blocks no window decided yet; on one without, for every reorg deeper than what it keeps. When
the node refuses for this reason alone a chain with more work than its own, it logs an error, once
for each of the last 16 such branches (`REFUSED_BRANCHES_REMEMBERED`), and at a start for the chain
with the most work: if the network is on that chain, the node needs an empty data directory to join it.

**Signatures.** Where a node deletes a body, its signature goes with it. Where the body stays, the
signature goes when the node replaces it with its proof (8.7), which a node does only for the ranges
whose last block is past the signatures' number and below the first undecided block. A node that
keeps signatures and bodies for the same number of blocks replaces none: they go together.

**What a pruned node serves.** It keeps every header. Of a block whose bodies are gone it answers a
peer's `GetBlockTxHashes` and `GetTxs` as for a block and transactions it does not hold, and lists no
proven range that starts below the last block of the ranges it deletes, one it is inside included
(8.5, "Serving"). It reports
the transactions as not included, and its API answers `spq_getBlock` with `BLOCK_PRUNED`. A block
the pass is inside is such a block; of its transactions, those no batch got to yet are still served
by hash and reported as included, until their batch. Each answer of `spq_getTransactionStatus`
carries the bodies' floor as `txs_kept_from_height`, read with the inclusion at one head: a
transaction reported as not included is in no block of the current chain from that height up, and
may be in one below it. It is 1 on a node that deleted no body of the current chain.

**Known limits.**

- A node that lacks blocks every peer it has pruned waits for a peer that kept them (3.5 step 4). It cannot
  tell such a peer before it asks: no message says what a node keeps.
- A node that holds the blocks, but whose proven chain ends below what its peers pruned, extends that chain
  only from a node that kept the bodies (8.5, "Serving"). Until it meets one, it keeps every signature and body
  above that end.
- A node stays on its chain when one with more work forks off below what it pruned, and does not
  recover by itself. A pruned node that first synced a chain with less work, from peers that held no
  better one, and pruned past the fork is such a node: it needs an empty data directory.
- While the finality windows are halted (4.10), a node deletes nothing from the first live block
  above the last decided one up, so what it keeps grows with the chain until a person acts.
- The rows of `block_releases` and `transfer_status` are not deleted.

---

## 6. Block production

What gets mined with proof of work, how a producer fills each field, and when it starts over.

### 6.1 The header and its AuxPoW

PoW is over the **block header**, through its hash. The transactions enter only through a commitment to their list
entries, each a transaction's hash with the public keys that signed the block's copy (`tx_entry`, item 35). A transaction hash covers the
transaction body, not its signature: the PoW binds which transactions a block holds and which keys signed them, not
which signature bytes were relayed.

The work itself is done on a Bitcoin-format block header (item 23). An **AuxPoW** is what proves it. Its fields,
in the order they are encoded:

| AuxPoW field | What it is |
|---|---|
| `coinbase_tx` | the Bitcoin block's coinbase transaction, without witness: exactly one Bitcoin transaction with a single input that spends nothing, longer than 64 bytes, so that it cannot be an inner node of the transaction tree, and at most 16,384 bytes |
| parent block hash | `SHA-256d(bitcoin_header)`, 32 bytes in the order SHA-256 outputs them. It is no field of its own: it is written from the header and checked against it |
| `coinbase_branch` | the sibling hashes from the coinbase, leaf 0, up to the header's Merkle root; at most 32 |
| coinbase index | 4 bytes, always 0 |
| `aux_branch` | the sibling hashes from this chain's slot up to the aux Merkle root; at most 30, none for a miner that works on this chain alone |
| `chain_index` | the slot the AuxPoW names for this chain in the aux tree, 4 bytes, little-endian |
| `bitcoin_header` | the 80-byte header the work was done on |

That is the layout of Namecoin's `CAuxPow`, the bytes merged-mining software hands in (6.8) and tools for
merge-mined chains read: the coinbase by its own length, each branch behind a count in Bitcoin's
`CompactSize`. It is the only encoding of an AuxPoW: what a node stores and what it relays.

**One encoding (a departure from the reference chains).** Namecoin and Dogecoin read that layout loosely.
They check nothing of the parent block hash, where Namecoin itself writes zeros, and they take the coinbase
with or without its witness, so one proof has many serializations there. A block hash here does not cover the
AuxPoW, so with a loose reading two nodes could hold different bytes for one block. An AuxPoW therefore has one
encoding, and the decoding of a stored row or of a peer's message refuses every other, each with its own
error and none of them normalized: a parent block hash that is not the hash of `bitcoin_header`, a coinbase
serialized with its witness or that is not the transaction the table describes, a coinbase index other than
0, a count that is not in its shortest form or is over its cap, bytes that end early or go on. The 32 bytes
of the parent block hash stay in the layout so that outside tools read a stored proof; since they are always
the real hash, they cannot differ between nodes. The loose reading is kept at one place, the mining port,
where a pool hands in a proof (6.8): what is read there becomes an AuxPoW, and the AuxPoW is stored and relayed in
its one encoding.

An AuxPoW is the proof of work of a header when all of these hold, checked in this order:

1. `SHA-256d(bitcoin_header)`, read as a number the way Bitcoin reads it, meets the header's `difficulty_target`:
   the whole 256-bit number is at most the target in full. The Bitcoin header's own target is not read.
2. The transaction ID of `coinbase_tx`, hashed up `coinbase_branch` as leaf 0, is the Merkle root in
   `bitcoin_header`.
3. Its input script holds the magic bytes `fa be 6d 6d` exactly once, followed by the aux root, the tree size
   and a slot nonce. The tree size is two to the power of the length of `aux_branch`.
4. The block hash, hashed up `aux_branch` from the slot that the slot nonce, the AuxPoW chain ID and the tree size fix,
   is the aux root.
5. `chain_index` is that slot, as Namecoin's and Dogecoin's `CAuxPow::check` ask last.

Steps 2 to 4 leave one unit of work one block to commit to. Nothing else of the Bitcoin block is checked: not its
previous block, its time or its other transactions, so it need not be a Bitcoin block at all. Byte orders and the
slot formula are those of Namecoin's `CAuxPow::check`, so that existing merged-mining software produces a valid
AuxPoW; magic bytes are required, where Namecoin still accepts a coinbase without them. The AuxPoW chain ID is 39 on every Starknet L1 network.

| Field | Source |
|---|---|
| `upgrade_id` | the ID of the upgrade in force at `height` (item 38) |
| `parent_hash` | the current head (always fully validated), never a pending or side-branch block |
| `height` | the head's height plus one (item 37) |
| `tx_list_commitment` | Merkle root of the ordered transaction list. Each leaf hashes the 32-byte `tx_hash` followed by the 32-byte `signer_keys_hash` under `SNPQ/TX-LIST/LEAF/v0` (item 35). |
| `release_commitment` | Merkle root of final releases in examination order (item 30). Each leaf contains the original 32-byte transaction hash followed by 0 for released or 1 for dropped. Both drop reasons share the same tag. Reschedules add no leaf. With no final release the root is the empty-list root. Leaf, node and empty-list hashes have their own domain tags (`SNPQ/RELEASE-LIST/...`). Each node derives the list from the parent state and timestamp and checks the root when applying the block (`Executor::apply_block`, 4.2). |
| `gas_used` | sum of the gas of the block's transactions, each in the state it executes against (6.2); ≤ `block_gas_limit` |
| `reward_address` | the address named by the mining call to receive the subsidy and all fees (6.4, 6.8) |
| `timestamp` | the local clock, or one second after the parent's timestamp if that is later (6.3) |
| `difficulty_target` | the difficulty adjustment, from the parent's height and timestamp and the genesis block's timestamp and target, in Bitcoin's compact form (6.3) |

`signer_keys_hash` is the ledger hash under `SNPQ/TX-LIST/SIGNERS/v0` of the two
lists exactly as encoded in `tx_entry` (2.0). Hash the sender count and its tagged keys,
then the guardian count and its tagged keys. Include both one-byte counts, even for
an empty role. The transaction hash and signature bytes are outside this digest.
Hash each pair of child digests left to right under `SNPQ/TX-LIST/NODE/v0` and carry
an unpaired digest up unchanged. An empty list hashes the empty byte string under
`SNPQ/TX-LIST/EMPTY/v0`.

The 160-byte header commits to final releases through `release_commitment`. It has no state
root. A difference confined to reschedules or drop reasons cannot be detected from
the header alone.

**The target is compact** (decided 2026-12-09). A header holds its target as Bitcoin's `nBits`: 4 bytes,
little-endian, a size in bytes and three bytes of the number, read and written as Bitcoin's `SetCompact` and
`GetCompact` do. In full it is a 256-bit number, and an AuxPoW meets it as Bitcoin's does (step 1 above). A header
whose target is not one of these does not decode, so it is refused where it enters, as any malformed message is:

- negative, zero, or too large for 256 bits, as Bitcoin refuses them;
- easier than `0x207fffff`, the easiest target of Bitcoin's regtest, which half of all hashes meet;
- harder than 2^64, `0x09010000`. This bound is this chain's own, where Bitcoin has none: it keeps a block's
  work below 2^192 and so a chain's work within 256 bits (2.0), and no network comes near it;
- not the compact form `GetCompact` gives its number. Bitcoin accepts such a header, since its hash covers the
  four bytes as they are; here one target has one encoding.

A rule that computes a target does it in full and rounds down to the compact form, toward the harder target, as
Bitcoin does.

### 6.2 Choosing the transactions

The producer takes transactions from the pool, at most one per sender (5.2).

The producer ranks mature pool transactions by descending signed `price`, then earliest
`first_seen`, then lowest transaction hash. This is local selection policy. A received
block may use any order that passes execution and all other block rules.

The producer runs releases and then executes the ranked transactions one by one: another
transaction of the block can fund a recipient or raise an alert, so only execution gives a
transaction's gas. One that passes and fits joins the block. One that fails takes no room
and leaves the pool. One that does not fit stays in the pool, and the producer tries the
next, until 50 in all did not fit (`MAX_MISFITS`, *policy*), since each costs an execution.
The header's `gas_used` sums the gas consumed by the included transactions (item 34).
By default, a block allows 4,096 transactions and 450,000,000 inclusion gas. Releases have
their own 450,000,000 gas budget and consume no transaction slots (item 30).

Each signature costs at least 56,240 gas including its key and signature
bytes. At most 8,001 signatures fit, below the prover's 16,384 per range.
Including verification, each scheme costs at least seven gas per byte of
key, tag and signature. The body and counts cost 16 gas per byte, so a block
carries less than 64.3 MB of signed transactions, within the pool's default 256 MiB.
Relay sends transaction lists and fetches transactions in batches of 32,
so the whole block need not fit in one 40 MiB frame.

A consequence of a single live transaction per account in the pool: through the pools, an account's transactions
confirm at least one block apart. The wallet sends the next one after the block with the previous one, and it can
go in the block after. This is a rule of the pool, not of a block (4.1).

Maturity: a transaction first seen at least `maturity_delay` ago, so that most peers already hold it and the
block validates without a fetch. Value *open*.

### 6.3 Timestamp rules

A header's timestamp is its producer's claim: no node can check it against the time the block was made. Three rules
bound it. They matter because the difficulty adjustment reads header timestamps, and because a delay counted in
block timestamps is only as long as those timestamps are honest.

- **Validity:** `timestamp >` the parent header's. A failure is a protocol violation, as a wrong target is. The
  chain's time never goes back. Bitcoin's own rule, above the median of the previous 11 blocks, is not taken: it
  lets one producer stamp a block several intervals in the past.
- **Validity.** `timestamp ≤ MAX_BLOCK_TIMESTAMP`, which is `u64::MAX` minus eight weeks in seconds.
  This leaves room for every allowed delay. A later timestamp is a protocol violation.
  A node refuses to start with a genesis header that exceeds this limit.
  Execution refuses a later time itself (`TxFailure::TimestampPastBound`), for a caller that names its own, and a
  stored row that holds a later time (of a request, or of an alert) does not decode.
- **Local acceptance, not validity:** a node does not accept a block stamped more than `F` seconds ahead of its own
  clock (`max_future_timestamp_secs`). The answer depends on when it is asked, so the block is not marked invalid
  and its sender is not penalized: an announced block is dropped, and a header sync stops at such a header without
  holding the peer to the work it claimed. The node learns the block again from the next announcement it cannot
  link. The chain's time is thus at most `F` ahead of real time, as long as honest nodes hold the bound.
- `F` is 30 seconds on the devnet: Ethereum's proof-of-work chain used 15, Bitcoin uses two hours. A block
  stamped that far ahead makes the next target at most 1.8% easier, at a half-life of 20 minutes. `F` must cover
  the disagreement between honest clocks, and every delay measured in block timestamps must be well above it, since
  one producer can shorten such a delay by up to `F`.
- The producer stamps `max(now, parent timestamp + 1)`: after a parent stamped ahead of its clock, its blocks carry
  the parent's time plus a second until the clock catches up. It builds no block stamped past `F` ahead of its own
  clock, which no node would accept yet, and waits for the clock instead.
- A chain therefore shows at most one block a second: blocks that come faster are stamped a second apart, run the
  chain's time ahead of the clock, and stop at `F`. The timestamps cannot show an interval under a second,
  so a network's block interval must be well above one.
- Clocks are not synchronized by the protocol: a node uses its system clock, which its operator keeps right (NTP).
  A producer whose clock runs more than `F` ahead has its blocks ignored until their time comes.
- *Implemented on the devnet:* the difficulty adjustment is ASERT, anchored at the genesis block. A block's
  target depends on its parent's height `h` and timestamp `t_h` alone:
  `target = start_target · 2^((t_h − t₀ − h·T) / τ)`, with `t₀` the genesis timestamp, `T` the network's block
  interval (20 seconds by default) and `τ`, the half-life, 60 intervals. One block per interval is due since `t₀`: a
  chain `τ` behind that schedule has half its starting difficulty, and one `τ` ahead twice it. The first block
  has the starting target. A chain whose hash rate changes returns to the interval and keeps a constant distance
  from the schedule, 60 blocks for each factor of 2.
  - The power is computed in integers, as Bitcoin Cash's `aserti3-2d` does: the exponent in 1/65536ths, rounded
    toward zero, and a cubic for its fraction, which is within 0.012% of the power
    (`FullTarget::mul_power_of_two`, checked against that rule's published vectors). The product is rounded down to
    the compact form (6.1).
  - A target past a limit is the limit: the easiest target, like Bitcoin's `powLimit`, and the hardest, 2^64. The
    starting target is 2^256 − 1 over `--difficulty`, rounded down the same way; a difficulty below 2 has no target a
    header may hold, and the command line refuses it.
  - A false timestamp, within the rules above, leaves nothing behind: each target is measured from the genesis
    block again. One stamped `F` ahead eases the next target by a factor of `2^(F/τ)`, and those of the blocks
    stamped just after it, until the clock has passed it.
  - Time without blocks counts as time behind the schedule. A network started long after its genesis timestamp, or
    stopped for hours, makes fast blocks at a low difficulty until it is back on schedule, so the genesis timestamp
    is the time the network starts.
  - The rule is `DifficultyAdjustment` in `starknet-pq-devnet`; the protocol crates only ask the rules they are
    given for the next target.

### 6.4 The reward

The header names the account the reward is paid to, `reward_address`, as a coinbase output does in Bitcoin: the
one the mining call that asked for the candidate named (6.8). The reward is minted into that account's balance
when the block is applied (4.2) and removed when the block is reverted. A producer configures no address.

The reward of the block at height `h`, `R(h)`, depends on its height alone, not on what the block holds
(`issuance_schedule::IssuanceSchedule`). A network's rules give two values: `T`, the total all blocks mint at
most, and `K`, the decay period in blocks. The rewards of the blocks 1 to `h` add up to

```text
M(h) = T × (1 − √(K / (K + h)))
```

and `R(h) = M(h) − M(h − 1)`. So the rewards shrink as the height grows, from about `T / (2K)` for the first
block, half of `T` is minted by height `3K`, and a chain of any length mints at most `T`.

Nodes compute `M(h)` in integers, so that all agree on it: `root = ⌊√⌊K × 2^192 / (K + h)⌋⌋`, a square root of
96 fraction bits in 256-bit arithmetic, and `M(h) = T − ⌊T × root / 2^96⌋`. Both roundings leave `M(h)` at or
below `T` and never let it decrease, and the rewards of a chain add up to `M` at its head exactly. They leave
`M(h)` at or above the formula's value, by less than `T / 2^96 + 1` base units, which is under two base units
for a `T` below 2^96; a block can be above the one before it by less than twice that margin.

Each included transaction pays `gas × price` once. After execution, credit `reward_address`
with `R(h) + Σ (gas × price)`. A delayed transfer pays its fee at inclusion.
[Release work](ACCOUNT_TX_DESIGN.md#42-how-many-a-block-releases) counts only against
`block_release_gas_limit` and earns no fee. Fees move existing balances, so total supply
grows by exactly `R(h)`. Reverting the block restores the previous balances.

A devnet and the testnet use `T` = 1,000 STRK and `K` = 1,000,000 blocks
(`chain_params::ISSUANCE_SCHEDULE`): block 1 mints about 0.0005 STRK.

**No waiting period for spending a reward.** A reward can be spent from the next block.
After a reorg the node rechecks spends against the new balances and drops any it can no longer fund (5.3).

### 6.5 When the template is rebuilt, and who mines it

A producer builds templates. A miner requests a **block candidate** with `createauxblock`
(6.8), naming the reward address.

**Production starts on a mining call (a departure from the implementation design).** A node
configured to produce builds nothing until a pool calls it: the first template or candidate
request starts production and is answered with a template built for it, or with none
while production waits for a sync (3.7). Production goes on while calls come, and stops
once none came, and no proof was handed in, for `IDLE_PRODUCTION_INTERVALS` (10) block
intervals: the node drops its template and its candidates, and the next call starts it
again. The implementation design has a producer build from startup. Bitcoin Core and
Dogecoin Core build a block only for a caller of `getblocktemplate` or `createauxblock`,
and so does this node, so that one nobody mines on spends no execution on templates. The
candidate keeps the exact timestamp used to simulate its template, including the release
phase. A rebuild can change the template while a miner continues working on an earlier
candidate.

| Event | Producer action |
|---|---|
| First mining call, or the first after production stopped | Start producing: build at once and answer with that template, unless production waits for a sync (3.7). |
| No mining call for `IDLE_PRODUCTION_INTERVALS` block intervals | Stop producing: drop the template and the candidates. |
| New head, including a fork switch (E6) | Rebuild immediately on the final head when producing, also during a sync that does not pause production (3.7). |
| A sync that pauses production starts or ends (3.7) | Withdraw the template and the candidates, and rebuild when it ends or no longer pauses production. Any other sync changes neither. |
| Template or candidate request | Rebuild before answering if the rebuild interval has elapsed, a transaction in the template has left the pool, or there is no template. |
| Admission or an idle clock tick | No template rebuild. |

The rebuild interval is a quarter of the block interval, and at least a second (*policy*):
5 s with blocks every 20 s. Most transactions that arrive after a head then enter the next
block. A shorter interval would execute more templates, and give a pool more jobs to send to
all its miners, for little gain.

The node serves templates on request. It logs pauses and resumptions locally.
A head change or a pause in production invalidates all outstanding candidates.
On the same head, the producer can still accept a proof for a remembered candidate (6.8).

**Own block found** (a proof for a remembered candidate, 2.7): the AuxPoW is checked like any other
(6.1); the rest of stateless validation holds by construction; store it (E3), apply it (E4, E6), announce it to
all peers (2.7), and start the next template on top of it. A transaction may have left the
pool since the candidate was issued. Check for the exact entry in `pool`,
`held_for_pending`, `candidate_txs` or `txs`. A proven mark for the listed keys
suffices (8.7). If any entry is unavailable, the node refuses the proof.

### 6.6 Genesis and the first blocks

**The genesis block** is part of the network configuration. It is not mined and not validated: it is valid by
definition, as in Bitcoin. It has no parent, no transactions and no reward. Its header carries what the rules need
to start from: the initial difficulty target and a timestamp, the time the network starts. Its hash identifies the
network (every block locator ends with it, section 3). It is never reverted: it is the deepest possible fork point.

**The genesis config digest.** A genesis block pays no reward, so its `reward_address` holds instead
`H("SNPQ/GENESIS-CONFIG/v0", config)` (`NodeConfig::genesis_config_digest`), and the node builds the whole header
from its config and rules (`NodeConfig::genesis_header`). In canonical order the preimage starts with the
chain ID, the genesis accounts (a `u32` count followed by each address and its `u128` balance in the
configured order), the block gas limit, the `u128` prices `min_price` and `max_price`, the block release
gas limit and the maximum transaction count per block as a `u64`.

`ConsensusRules::encode_genesis_rules` appends two launch rules in this order. Each tag is one byte and
all integers are little-endian.

1. **Issuance.** Testnet and devnet use tag 1 for the inverse square root schedule with the integer rounding
   in 6.4, followed by `T` in base units (`u128`) and `K` in blocks (`u64`). The entire reward goes
   to the header's reward address. The library also supports a
   constant subsidy (`FixedTargetRules`), tag 0 followed by the per-block amount (`u128`).
2. **Difficulty.** Tag 0 keeps the genesis target fixed. Tag 1 selects ASERT (6.3), followed by the
   target block interval and the half-life, both in seconds (`u64`). With fixed difficulty the interval
   only affects local policy.

The header itself binds the starting target, timestamp and first upgrade ID. Production and validation
use that same target and timestamp. Nodes that differ on any committed field have no common block (3.3).
The data directory is bound to the resulting genesis hash. Later upgrades (item 38) leave it unchanged.

**The testnet preset.** A node of `starknet-pq-devnet`, or of a process built on it, joins the testnet unless it
is given `--devnet`. The testnet's rules are fixed (`testnet_preset::TESTNET_PARAMS`), and without `--devnet`
the command line takes no flag that sets one: the chain ID, genesis timestamp, starting difficulty, price
bounds, block interval or difficulty adjustment. Its genesis accounts, the faucet, the simulator source and the
bridge's treasury with 1 billion STRK each, are literals in the node, which derives no key to fund them. Before
it opens storage it refuses to start unless its parameters are the testnet's and its settings give the pinned
genesis hash. The parameter check also covers the unrounded difficulty and any later upgrades. The keys of
those accounts were made in secret, so `spq_getNetwork` answers a null `funded_accounts`. A node given `--devnet` starts from
`chain_params::DEVNET_PARAMS`, which those flags change, and derives its funded accounts from its parameters.
Both presets use the same [gas limits and bid bounds](GAS_PRICING.md).
Testnet uses `SNL1_TESTNET`. Devnets default to `SNL1_DEVNET` and can select another ID with
`--chain-id`. Both `SNL1_TESTNET` and `SNL1_MAINNET` are reserved. Each chain ID has 1–32 uppercase
ASCII letters, digits or underscores. Its binary encoding pads the name on the right with zeros
to 32 bytes. Choose a distinct ID for each independent chain. Changing the genesis timestamp
alone leaves transaction signatures valid across chains.

**The state after genesis** is a config value, `genesis_accounts`: a list of (address, balance). It is **empty** on
a real network: every account has balance 0 and nonce 0. A development network, the testnet included, may fill
it, to have funded accounts from the first block.

**Block 1** is valid by the ordinary rules:

- its parent is the genesis hash, and its AuxPoW carries the work of the initial target (genesis itself has no
  AuxPoW);
- its transaction list is empty. With an empty state it has to be: no account can pay, so any transaction fails
  the Balance rule. An empty block is valid (4.1);
- its `gas_used` is 0, and
- applying it mints `R(1)` into its header's `reward_address`, the one the mining call named (6.8). That is the first balance on the chain.

So the rewards create the chain's supply. Blocks stay empty until a producer that was paid sends a transaction;
its transaction is valid on the state from the block after its reward, enters the pool (4.4) and can be included.
No rule is special for the first blocks.

### 6.7 Open questions

- The values of `T` and `K`, the total of the block rewards and their decay period (6.4).
- The value of `maturity_delay` (6.2).
- The pool interface (6.8): the fields and byte orders of `createauxblock` and `submitauxblock` are Namecoin's
  (6.8, step 2), to be checked against the pool software they are tested with and confirmed with miners before
  they are frozen (requirement 3); whether the producer tells the pool that a new candidate is ready, where the two calls leave the pool to
  ask again; how long a producer keeps a candidate a pool may still submit a proof for.
- The value of `F`, the bound on a timestamp ahead of the local clock (6.3).

---

### 6.8 Mining pools: the plan, and what of it is built

This subsection says where merge mining is going, so that changes to what is in the code go the same way. What
it plans is not in the code: the change of the stored and relayed format. The two calls are built. Where it describes the AuxPoW and its check as they are today, it says so.

**What is asked.** The requirements behind the implementation design ask that a Bitcoin pool mines this chain
with what it already runs for other merge-mined chains: no change to ASICs, firmware or Stratum, one commitment
in its coinbase, and a node of this chain beside it (requirements 2 and 3). The reward goes to the miner's
address (requirement 8).

**What is decided.** A pool builds its own blocks: it runs a producer of this chain as a daemon
beside its own software, talks to it by RPC, and is paid as a producer. The whole block reward goes to the
header's `reward_address` (6.4), which is the address the pool names. No rule pays whoever did the work apart
from that, and an AuxPoW names nobody (6.1). This answers the requirements' open question of whether miners build
blocks themselves or commit to another party's.

A producer that serves these calls takes `reward_address` from the call (6.4): the pool, not the daemon's
operator, says where each candidate pays, as pool software expects. A producer configures no address at all: its
template (6.5) names none, and every block a miner makes pays the address of its call.

**How a pool and its producer talk.** Through the two calls merge-mined chains since Namecoin offer, as JSON-RPC
on the producer:

1. The pool calls `createauxblock(address)`, with the address it wants the reward at.
2. The producer builds a candidate whose `reward_address` is that address, and answers with the candidate's
   block hash, the AuxPoW chain ID and the target. The answer has the seven fields of Namecoin's: `hash`, `chainid`,
   `previousblockhash`, `coinbasevalue`, `bits`, `height`, and the full target, named `target` or `_target`;
   and one of its own, `coinbasevaluebaseunits`.
   A hash is written as Namecoin writes one, the hex of its bytes in reversed order; the full target as the
   hex of its bytes, least significant first; `bits` as the eight hex digits of the compact target. The
   miner's reader of the answer (`aux_block` in `starknet-pq-miner`) refuses any other form, and `bits` that
   are not the compact target of a header (`compact_target::CompactTarget::from_bits`); it does not compare the
   full target with `bits`.
3. The pool mines Bitcoin as it always does, with that hash in its coinbase's aux Merkle tree.
4. When a Bitcoin header meets this chain's target, the pool calls `submitauxblock(hash, auxpow)` with the proof.
5. The producer checks the proof against the candidate of that hash (6.1), stores the block and relays it. The
   reward is the candidate's, so it goes to the address of step 1.

**What that needs of this chain.**

| | Need | State |
|---|---|---|
| 1 | The hash the pool is handed is exactly what the proof commits to, since pool software puts it in its tree as it is | done: the leaf is the block hash (6.1) |
| 2 | The proof is checked by the rules pool software builds it for | done for a proof with the magic bytes: 6.1 takes Namecoin's `CAuxPow::check` for the leaf, the byte orders and the slot formula, and is tested on a recorded Dogecoin block and, with its work, on a recorded Namecoin block. It is stricter in three ways: the magic bytes are required, the coinbase is parsed in full, and it must be longer than a Merkle node. A proof Namecoin accepts without the magic bytes is refused here; step 2 of the order of work shows whether pool software sends any such proof |
| 3 | The producer reads the proof in the bytes a pool sends | done: `submitted_aux_pow::read_submitted_aux_pow` reads Namecoin's `CAuxPow` serialization as loosely as the reference chains do, with or without the coinbase's witness and whatever the parent block hash, into an AuxPoW, and is tested on the recorded Dogecoin block, on recorded Namecoin blocks whose parent header is in Bitcoin's format (one checked with its work against the block's own target) and on the proof Namecoin Core's test helper makes. It refuses a proof whose coinbase index is not 0, as Dogecoin does, and one whose transaction is not a coinbase an AuxPoW holds. The chain index is kept as written, and the check of 6.1 holds it to the chain's slot. The recorded blocks whose proof has the hash of the parent header are, byte for byte, the encoding of their AuxPoW. Nothing else converts between the two: a miner that submits its own proof hands in the encoding of its AuxPoW |
| 4 | The producer offers the two calls | done: `aux_calls` in `starknet-pq-api`, on the mining port of a devnet node (see "In the code" below), tested through the miner's client |

**One format, the pools'.** What a node decodes, stores and relays is the AuxPoW in the layout pools
serialize it in, in one encoding of it (6.1). A proof as a pool hands it in is read loosely and becomes an AuxPoW:
a proof that is already that encoding is stored byte for byte, and any other is stored as the encoding of its
AuxPoW, with the hash of the parent header in the parent block hash and the coinbase without its witness.

**Order of work.**

1. The two calls on the producer, which hand the proof, through the reader of the standard AuxPoW bytes,
   to the check of 6.1 (built).
2. A run against existing pool software on a local network: the pool fetches a candidate, mines it, submits the
   proof, and a second node accepts the block and sees the reward at the pool's address. It comes right after
   the calls because the devnets' miner and the producer are written together, so a misreading of the calls
   would be in both and no test of ours would show it; software written elsewhere can. It is run by hand, not
   in CI, and of the steps below only the last waits for it. Not run yet.
3. The devnets' miner becomes a client of the same two calls, so that a devnet runs what a pool runs (built,
   see "In the code" below; it is the only miner the devnet's binary, scripts and flows have).
4. Miners use the mining API. The node stores and relays the AuxPoW layout in section 6.1.

**Network identity (requirement 7).** A proof commits to a block hash, and a block hash commits to its chain
down to genesis. Two networks differ in their genesis block, so a proof for a block of one is a proof for no
block of the other. A fork shares its blocks up to the fork point, and a proof for one of those is a proof for
the same block on both sides. All Starknet L1 networks share AuxPoW chain ID 39, so a pool can include only one of them in a given aux tree.

**In the code: the candidates of the calls.** The node's side of `createauxblock` is built
(`Node::request_candidate`), and so is its side of `submitauxblock`, below. A process reaches both through its
node's handle (`NodeHandle::request_candidate` and `NodeHandle::submit_aux_proof` in `starknet-pq-net`), whose
service logs the warning at the cap. The port that serves them is built
(`mining_server::serve_mining` in `starknet-pq-api`), and so are the two calls on it, below: it answers `POST /` alone, 404 for
another path and 405 for another HTTP method, with no CORS headers, and asks for HTTP basic authentication
unless that is turned off. A credential is a user and a password, kept as a digest, or a user and a salted
hash of its password in the format of Bitcoin Core's `rpcauth` (`user:salt$hash`, the hash HMAC-SHA256 of the
password keyed with the salt's text), of which there may be several; what a caller presents is compared with
each in constant time. A caller without one is answered 401 with the challenge `Basic realm="jsonrpc"` and no body, and one
with a wrong one waits 250 ms for that answer. Bitcoin Core makes it wait as long, on one of a few worker
threads; here the wait holds no thread, so it delays each guess and bounds none made in parallel. The
credential's header is taken off a request before the JSON-RPC service gets it, and one longer than 4,096 bytes is
refused unread; a user and a password too long for such a header (3,066 bytes with their colon) are refused as a
credential, and so is a salted hash of a user that long. A process can also make a credential for itself (`mining_cookie::CookieFile`), as Bitcoin Core's
`.cookie`: the user `__cookie__` with a password of 64 hex digits from 32 random bytes of the operating system,
new at every start, written as one line `__cookie__:<password>` to a file that only its owner reads (on Unix), and removed
when the process drops it. A devnet `run` process with a data directory serves the port on `127.0.0.1:9550` with no flag, and
`--mining-listen` moves it (`mining_rpc_config` in `starknet-pq-devnet`); its credentials are `--mining-user` with `--mining-password`,
`--mining-auth` for each salted hash, and the cookie, written at `--mining-cookie-file` when that is given and
otherwise at `.cookie` in the data directory when there is no other credential, once the node holds its data
directory and has bound the port; `--mining-no-auth` turns authentication off. With authentication on and no
credential, cookie path or data directory the process does not start. A call and its answer are read and
written as pool software does (`mining_call` in `starknet-pq-api`), not as JSON-RPC 2.0 alone: the request's
`jsonrpc` member may be `"2.0"`, `"1.0"`, anything else or absent, its parameters are given by position, and
the answer always has `result`, `error` and `id`, with `"jsonrpc":"2.0"` beside them to a call that says it is
JSON-RPC 2.0. A batch is refused (-32600), which Bitcoin Core serves. JSON that is neither an object nor an
array is a parse error (-32700), as in Bitcoin Core. A call without an `id` is answered with `id` `null`. The HTTP status of an error is Bitcoin
Core's: 404 for a method that is not found, 400 for an invalid request and 500 otherwise, and 200 for the error of a call
that says it is JSON-RPC 2.0; a request that is no call gets 400 or 500 whatever it says. The port answers its calls with it (`mining_call_service`): a request body longer
than the limit (256 KiB by default) is answered 413. The port closes excess connections
(above 256 by default) without an HTTP response and counts each refusal once. At shutdown, all
active calls share one request timeout to finish. The mining port serves HTTP/1.1 (`mining_server`).
A caller has 30 seconds to send a request's head, counted from when the
connection opens or the answer before it is written, and then 30 seconds for its body; a connection whose head
or body takes longer is closed without an answer, so one that is open and sends nothing is closed after 30
seconds. The value is the default of Bitcoin Core's `-rpcservertimeout`, which there is the longest a connection
may be silent; here a request is bounded as a whole, at twice that. The port counts, for the process's
metrics, its calls by method, each `submitauxblock` by its outcome (stored, or the one reason it was not), and
the requests it refused before it read a method, by reason (`mining_counters`). The API counts the time
its methods took, each submission by its outcome, and the distinct senders of submissions that
returned `pool` in the last hour, including verified retries (`api_counters`). It names no account.
The two calls are built on it (`aux_calls`), and a devnet node's port serves them. `createauxblock`
takes one string, the address as the API writes it (`0x` and 64 lowercase hex digits; -5 otherwise), and answers
Namecoin's seven fields, the full target under the name `target`, or under `_target` on a port told so
(`aux_calls::TargetName`; `--mining-target-name` on a devnet node): Namecoin Core answers `_target`, and Dogecoin
Core `target` unless it is told to answer as Namecoin does, so pool software reads one or the other. A node with
no candidate answers -10. `coinbasevalue` is the candidate's credit, the block reward and the fees of
its transactions, in units of 10^-8 STRK and rounded down, a JSON whole number (`coinbase_value`): the reference
chains put a 64-bit amount of 10^-8 of their coin there, and pool software reads the field as a whole number into
64 bits, while amounts here are 128-bit and in a finer unit. The exact credit is answered beside it as
`coinbasevaluebaseunits`, a string of decimal digits in base units, a field of this port's own that pool software
ignores. The conversion reads the unit's decimals from one constant, `starknet_pq_ledger_core::UNIT_DECIMALS`, 18 (item 15);
with it a devnet's `coinbasevalue` is 0, its amounts being far below one unit. The rounding refuses no candidate: one that credits less than a unit is answered 0. Only a credit past the
64-bit bound is refused: a credit that `coinbasevalue` cannot say in 64 bits is a
broken invariant, answered -32603 with the amount and no value in its place
(`coinbase_value::CreditPastCoinbaseValueError`): a credit is paid out of balances and the block reward, so it is below
the supply, and the bound is 2^64 units of 10^-8 STRK, about 1.8 x 10^11 STRK. Nothing in the rules caps the supply
there; a network's parameters keep it below. `submitauxblock` takes two strings, the hash as `GetHex` writes it and the proof as hex, both read in
either case: a hash that is not 64 hex digits is answered -8, and a proof that is not hex, or longer than 32,768
bytes, -22, before the node is asked. Then -10 while a sync pauses production (3.7), -8 for an unknown hash, -22 for a proof that does
not decode, `false` for a proof that fails, or passes and its block does not join the chain (a transaction of
it is gone, so it is not stored, or its state validation fails, which leaves it in storage off the chain), with
the reason logged as a warning, and `true` when the block joins the chain, as the new head: a candidate extends
the head, and one of an earlier head is no candidate any more (-8), so no valid block of a proof lands on a side
branch. Either call is answered -1 for another number of parameters and -3 for one that is not a string,
as Bitcoin Core does. The port also answers `help` (`help_call`), since pool software asks a node which calls it
has and searches the answer for the two names: without a command the usage line of every method the port serves,
under a line per category as Bitcoin Core's `help` lists its own; with a method's name its usage and a sentence;
with another name the text `help: unknown command: NAME`, which is Bitcoin Core's answer and no error. It is behind
the same credential and counted by method like the other calls. So is `getnetworkinfo` (`node_build`), which pool
software calls before it takes work, refusing a node whose `connections` is 0: it answers six fields of Bitcoin
Core's, `version` and `subversion` of the build, `protocolversion` of the peer protocol, `connections`, the
number of connections to peers that are open, one whose handshake is not done included, as Bitcoin Core counts its
own, and `connections_in` and `connections_out`, those the peers opened and those the node opened, both read in one
turn of the node so that they add up to `connections`. No other field is answered and none is made up. The node has
no value for `localservices`, `localservicesnames`, `timeoffset`, `networkactive`, `networks`, `relayfee`,
`incrementalfee`, `localaddresses` and `warnings`. `localrelay` is not published: the node's `relay_txs` says it
keeps a transaction pool and wants announcements, which is not shown to mean what Bitcoin Core's field does.

After any template rebuild (6.5), making a new candidate for a reward address costs
one header hash. Candidates of the same template share its transactions and timestamp.
The answer includes the block hash, header, height and credit to the address (6.4).

On the same head, the producer returns the previous candidate for an address until the
template lists other transactions. A candidate's timestamp stays valid as the clock advances
on that head (6.3).

The node refuses the call while a sync pauses production (3.7), when it has no template or when the combined
block reward and fees exceed the largest amount (4.2).
Candidates are remembered by block hash, up to a cap (*policy*, 1,000 by default, at most
10,000): at the cap the oldest is forgotten and the answer says so, for the caller to log a warning. The same cap
bounds the signed transactions kept for candidates (6.5). The producer releases each
copy when it forgets the last candidate that needs it.

**In the code: a proof for a candidate.** The node's side of `submitauxblock` is `Node::submit_aux_proof`,
which takes a block hash and the proof in the bytes a pool sends. The hash is looked up first, among the
candidates made for reward addresses on the current head, as Namecoin does: one that is of none is refused
whatever the bytes are. The bytes are then
read loosely into an AuxPoW (`submitted_aux_pow::read_submitted_aux_pow`), and the AuxPoW is checked
against the candidate's hash and target (6.1), the chain index it names included: a proof that names
another slot than the one the coinbase and the AuxPoW chain ID fix is refused. A proof that passes makes the candidate's block, as in 6.5 ("own block found"):
it is stored with that AuxPoW, and when it joins the chain it becomes the head and is relayed, and the new head
drops every candidate. A proof that does not decode or fails the check changes nothing and leaves the candidate
held, since another proof may still complete it. The node says which of these happened, and also where a proof
passed and made no head: a transaction of the candidate is held nowhere any more (6.5), so that no block is
stored, or the block was stored and did not join the chain. It refuses a proof while a sync pauses production (3.7).

**In the code: the miner that calls.** The client's side of the two calls is built as a library in
`starknet-pq-miner`, and `spq-miner --mining-rpc URL` runs it as a process that is no node, with one
hashing thread per core unless told otherwise (step 3 of the order of work). A task
(`aux_work_fetcher`) calls `createauxblock` every second with the miner's reward address and gives the answer's
work, the block hash at the target of `bits`, to a pool of hashing threads (`hashing_pool`), each on extra
nonces of its own. A proof a thread finds is handed in with `submitauxblock` as the encoding of its AuxPoW,
which is the AuxPoW bytes the call takes; the task then calls `createauxblock` at once. A call is given
5 s (*policy*). A poll that fails, times out or answers what is not work is logged and counted, and the threads
stay on the last work answered; before a first answer they are idle. A proof is handed in once: `true` counts
as accepted, `false` as refused, a failure as failed, and none is tried again. The threads go on hashing the
same work while a proof is handed in. The task remembers its last 8 answers; a proof for a
block that is none of theirs is counted as failed and not handed in.

## 7. Open: reorgs, sync without a state root, chain proofs, block interval

Decisions so far are marked; the rest is open.

### 7.1 Requirement: frequent reorgs

Reorgs are expected to be frequent, and the design must fit them rather than treat them as rare.

- Already in the design: a reorg is `revert` and `apply` over stored blocks (4.6), from undo records and with no signature
  verified; side-chain blocks are stored, so a switch back needs no refetch; transactions of abandoned blocks are
  offered back to the pool and nothing is resent (E5, E6); pending blocks keep parent links; the first-seen rule and
  announce-on-switch.
- Cost: proportional to the transactions on both sides of the fork. State validation of side branches is deferred to
  the switch, so a branch the node never adopts costs it no execution at all.
- Open: keeping the first-seen block on a tie rests on ties being rare and therefore deliberate. With frequent
  accidental ties that argument weakens; whether first-seen alone is enough follows from the block interval (7.4).
- Asked of the testnet: stale-block rate, propagation time and reorg depth distribution as first-class metrics.

### 7.2 Sync and retention without a state root

Testnet: full history; a new node replays from genesis (section 3), applying every block and verifying every
signature. Fast sync (section 8) verifies proofs in place of the signatures of the transactions they cover
(8.5).

The protocol has no state root and no snapshot: no header says anything about the state, and no
message carries state. Inside the protocol this means:

- **A light client cannot be shown a balance**, only that a transaction is in a block (the Merkle root of 6.1).
- **A pruned node** must keep the undo records it may need to `revert` (the deepest reorg it wants to survive), and
  cannot serve syncing nodes.

**Sync without replay is a node's own choice, outside the system.** It is not the fast sync of section 8, which
replays. Instead of replaying, a node may:

1. sync the headers (section 3), so it knows block `B` is on the most-work chain;
2. obtain and verify a proof that the state after block `B` has state root `SR`;
3. download that state from wherever it is made available (data availability), and check it against `SR`;
4. load it into `accounts` and continue from `B` with the normal protocol.

Who produces such proofs, how `SR` is defined and who serves the state are not part of this design. Block validity
and the peer protocol do not depend on them, and a node that replays from genesis never sees them.

### 7.3 Chain proof (open; **not for now**)

A recursive STARK "there is a valid chain from genesis to this header with total work `W`".

- Decided: we start without it. Keep the header and the difficulty adjustment STARK-friendly (fixed-size fields,
  integer arithmetic over a short window, a simple timestamp rule) so that it stays possible.
- Decided: when it comes, it must cover **validity**, not work alone. With no state root, that proof has to carry a
  state commitment of its own between steps (the Nonce and Balance rules read the state), and to verify every
  signature inside the proof.
- What it would buy: bridges, light clients, and sync without replay (7.2). For the producer network it changes
  nothing: relay stays header-based.
- The chain proof of fast sync (8.4) is a narrower thing: which keys signed the chain's
  transactions, with no state and no work. It spares a syncing node the signatures, not the replay.

### 7.4 Block interval (open)

The interval `T` matters relative to the propagation delay `Δ`: a producer that hasn't seen the latest block mines
on the previous one, and the stale fraction is about `1 − e^(−Δ/T)`. Bitcoin: `T` = 600 s, under 1% stale. Ethereum
PoW: `T` ≈ 13 s, ~7% stale, paid for as uncles. Kaspa: 1–10 blocks/s only by using a DAG (GHOSTDAG).

- At `T` = 1 s with `Δ` ≈ 300 ms (about the best a global network does for a header plus its transaction list)
  roughly a quarter of blocks collide; if a recipient must first fetch transactions it lacks, each with its
  signature, `Δ` is larger and more do. The maturity delay (6.2) is what keeps fetches off the relay path.
- A high stale rate wastes honest work: colliding honest blocks are orphaned while a private attacker chain loses
  nothing, so the attacker outpaces the honest chain below half the hash power (about 46% at `Δ/T` = 0.3, 38% at
  `Δ/T` = 1). It also makes reorgs of depth 2–3 routine (each one a revert and apply, 7.1), makes first-seen ties
  ordinary, and puts timestamps at the granularity of clock skew. It buys user latency, not throughput.
- Recommendation: on a longest-chain PoW, `T` around 10 s, which keeps the stale rate in the low percent with this
  relay design. If 1-s blocks are a requirement, that is a consensus change (a DAG; reference: rusty-kaspa), not a
  parameter. Decide together with the maturity delay.

---

## 8. Fast sync

A node that joins late reaches the head by verifying proofs in place of the signatures of the transactions
they cover; a transaction no proof covers it fetches whole and verifies by its signatures (8.2). Everything
else it does unchanged: headers, stateless validation, execution. A block is valid by 4.1 alone; a proof is
one more way for a node to check the Authorization rule of blocks it already has. A node that verified blocks
by their signatures may replace those signatures with proven marks once a chain proof covers them (8.7).

A prover proves which keys signed each transaction and folds everything into one **chain proof**. A node
fetches the covered transactions without their signatures, and nothing that says who signed: each block's
transaction list names the keys. It executes one interval, the blocks one reply covers, in memory, derives
from the blocks what the proof must say, and commits the interval only if the proof verifies.

**Not built yet**, beside what a part below says is not: the prover (8.9) reports no metrics.

### 8.1 The proof

For every **entry**, the proof states that a key with that hash signed that transaction. The hash commits to
the scheme tag and the public key selected under the account policy (4.2).

```
entry         tx_hash (32 bytes), key_hash (32 bytes); one per signature
leaf output   H("SNPQ/AUTHORIZATION-LIST/v0", SIGNATURES_PER_LEAF entries)
fold output   BLAKE2s(circuit_hash_left ‖ output_left ‖ circuit_hash_right ‖ output_right)
```

- **A leaf** verifies `SIGNATURES_PER_LEAF` signatures; **a leaf fold** verifies two leaf proofs; **a fold**
  verifies two proofs of either fold. The two folds have one layout, so any two of their proofs fold, and the
  result has the size of one. Each leaf has a layout of its own, which may be larger than the folds', since
  a fold's rows grow little with the size of the proofs it verifies. Each scheme's part of a list (8.4) is cut, in order, into leaves of that scheme; the last leaf is filled by
  repeating the last entry. The leaf fold folds the leaves two by two, left to right, a last leaf with itself;
  the fold then folds those two by two, left to right, layer by layer, and a last node without a partner moves
  up a layer. A single leaf fold folds with itself, so the root is always a proof of the fold.
- **Keys and signatures stay with the prover.** The one public output is the root's digest. A signature signs
  the body's hash, which is `tx_hash`, so the proof never sees a body.
- **Entries are never sent.** A node derives them from the block: the transaction hash and the hashes of the public keys in
  its transaction list (item 35), for the transactions a proof covers (8.2).
- **Not a proof of execution.** This one proves which keys signed, and names no header and no state.
- **SHA-256 compression.** The proving repo's circuits crate constrains it with three
  components of its own (`u32_add`, `sha256_schedule`, `sha256_rounds`), present in a proof only
  when the circuit uses them: one compression is 6 schedule, 16 rounds and 8 add rows. The
  two SHA2 leaves (128s and 128f) use them; the other circuits use none. The SLH-BLAKE2s-128s leaf's
  key did not move with them; the folds' did, with the fold layout, grown to hold the fold of
  two SHA2 leaf proofs.
- **Format.** A one-byte tag fixes the circuit and its parameters, and a node accepts only its network's. Tag 0
  is the standard format (`AuthorizationProofConfig::standard`: 99 signatures per SLH-BLAKE2s-128s leaf, the most its 2^25-row
  trace holds, under folds on a 2^23-row trace, FRI at blowup 2 with 153 queries and 27 bits of grinding:
  103.5 bits in the query phase in the Johnson radius regime, 0.5 bit a query; in the commit phase, 24 bits of
  grinding before the first folding challenge and, as each fold of step 4 shrinks the domain 16 times, 4 bits
  fewer before each later one, down to none: six grinds on the 2^23-row trace of the root proof, 24, 20, 16,
  12, 8 and 4 bits, each round at least as sound as the first). A format proves the signatures of a set of
  schemes, each with a leaf and a leaf fold of its own (`AuthorizationProofConfig::leaves`, in the order of
  the schemes' tags), under one fold; both formats prove all four schemes (tags 1 to 4). The
  standard SHA2 leaf verifies 65 signatures, the most a 2^22-row `sha256_rounds` trace holds
  (3,999 compressions a signature), on a 2^24-row trace; the folds' layout holds the fold of two
  of its proofs (7,893,440 G-gate rows of the 2^23). Each 128f leaf is on the targets of the
  128s leaf of its suite, which it fits with a third as many signatures (21 SHA2-128f, 33
  BLAKE2s-128f), so the two have one layout and share one leaf fold: the standard format has
  seven circuits, four leaves, two leaf folds and the fold. Tag 255
  (`crates/starknet-pq-proof-verifier`) is an insecure test format (one signature per leaf of
  each scheme, each leaf on a layout of its own, 4 queries) that proves in seconds on
  a laptop, for tests alone: no binary offers it.
- **Signature circuit.** The library checks all four schemes, either hash suite at either
  parameter set, and has a leaf circuit for each (`LeafScheme`); which of them a format proves
  is its config's leaves (8.2). The builder fixes the hash suite, parameters and signature
  length. The 128s circuits use 30 digest bytes, the 128f ones 34 from two MGF1 blocks. The
  SHA2 suite uses MGF1 even for its first digest block. Its tree hashes reuse the padded
  public seed and encode each address in 22 bytes, on the SHA-256 components above, its words
  big-endian as SHA-256 reads them. A 128f signature takes about three times the hashing of
  a 128s one in the circuit (12,346 BLAKE2s or 12,083 SHA-256 compressions against 4,230 and
  3,999), so a leaf of its size holds a third as many: 33 SLH-BLAKE2s-128f signatures on a
  2^25-row `blake_g_gate` trace, 21 SLH-DSA-SHA2-128f ones on a 2^22-row `sha256_rounds`
  trace. A leaf fixes its scheme's tag in the key hash it computes, so a key of another scheme
  never matches it.
- **Costs** under the standard format, measured with `authorization_proof_cost` on an e2-standard-32 (Intel at
  2.2 GHz), the machine the devnet's workers run on, before the SHA2 leaf and the larger fold
  layout it brought (the SHA2 leaf and the memory now are measured under "Memory" in section 8.9,
  on another machine; by its cells the SHA2 leaf was estimated at about a tenth over the BLAKE2s
  leaf's for 65 signatures, about 1.6 times per signature):
  - a proof is 1,185,700 bytes whatever it covers (1,185,676 measured before the commit-phase grinding, whose
    six 4-byte nonces, one per grind, the proving crates' size formula adds), against 7,856 bytes per
    signature, so it is smaller than the signatures it covers from 151 of them; `MAX_AUTHORIZATION_PROOF_BYTES` is 2 MiB;
  - verifying one takes about 0.95 s;
  - proving 99 signatures (a leaf, its leaf fold and the root) takes about 106 s and 198 (two leaves) about
    165 s, so a leaf takes about 59 s and a leaf fold with a fold about 47 s, about 24 s each, after a setup
    of about 33 s, with about 93 GiB of memory at the peak whatever the list (91.1 to 93.0 GiB for 22, 99 and
    198 signatures), measured before the SHA2 leaf and the larger fold layout (memory now: section 8.9). A leaf is padded to its trace whatever it holds (22 signatures take 104 s), so a tree of
    full leaves costs a worker about 0.84 s per signature. At 22 signatures a leaf, on one 2^23-row layout,
    the same machine took about 55 s for 22 and 73 s for 44 (a leaf 17 s, a fold 19 s), about 1.65 s per
    signature, in 31.5 GiB.

### 8.2 Which transactions a proof covers

A transaction is **covered** when every key its block lists for it (item 35) is of a scheme the proof format
proves (8.1): all four under both formats (`proof_coverage::is_covered`, over
`ProofVerifier::proves_scheme`, which the prover follows too). One key of a scheme the format does not
prove leaves the whole transaction uncovered: a node fetches it whole and verifies all its signatures
directly.

- **No peer says what is covered.** The header commits to the listed keys and the format fixes the schemes, so
  the prover and every node find the same covered transactions and the same entries. The policies in force
  play no part in it.
- **The rule is part of the format.** Changing which schemes a format proves changes which entries its proofs
  are of, so it needs another format tag, or a reset.
- **A prover cannot leave a transaction out.** Nodes expect an entry for each key of a covered transaction, so
  a prover that cannot prove one of them cannot extend the proven chain past its block.
- Once a format proves every scheme the network accepts, every transaction is covered, and the path for
  uncovered ones has nothing left to do.

(A departure. The implementation design sends a record a transaction beside the proof: whether it is covered,
and one bit per logical key that signed. The code sends none. The transaction list names the keys
that signed, and execution holds them to the policies in force, so a record only repeats what a node already has.)

### 8.3 Authorization by account policy

Every transaction, covered or not, executes under the keys its block's transaction list names (item 35):

1. Find the account (table below) and take its policy in force at the block's timestamp from the state
   (item 31).
2. For a transfer or change, resolve the signed triplet. Require exactly the
   owner keys it requests and, when required, the named guardian's own
   guardian threshold. For an alert, require the sender's watcher threshold
   and no guardian. Each key must be the protocol-selected slot for its role
   under the unsafe schemes of the block's height (item 38). An interval can span an
   upgrade, so they are looked up for each block.

Apart from execution, and from the transaction list alone (`proof_coverage`):

- A covered transaction gives one entry per listed key, sender first, then guardian. Each entry
   pairs the transaction hash with the hash of that public key, and carries
   the key's scheme (`TaggedAuthorizationEntry`), which picks the leaf that proves it
   (8.4). The scheme is the listed key's, read from the key's tag in the
   transaction list, never a word of a peer beside it; it is not part of the
   entry's bytes.
- The entries are what the proof must cover: the keys the list names. A proof that is
  not of those entries does not verify (8.5).
- **A policy change** is authorized by the policy in force at its request. Transactions take their keys from
  the new one from the first block at which the change is due.
- **A delayed transfer** is authorized when its request is included. Its release is no transaction: the
  release phase of a block pays it, and has no entry.

### 8.4 Ranges and the chain proof

- **A range** is a run of consecutive blocks, the prover's unit of work: workers prove ranges in parallel. It
  closes at `RANGE_MAX_SIGNATURES` or `RANGE_MAX_BLOCKS`, once its blocks are `RANGE_DEPTH` deep. Ranges chain
  from genesis: each starts where the previous one ended. **Every range has at least one entry**: a proof
  needs one (8.1), so the prover waits for a covered signature even past `RANGE_MAX_BLOCKS`. Uncovered
  transactions still count toward the transaction limit (8.9). A node refuses a listed range with no
  entry. Empty blocks need no proof, so the proven chain's end waits through an idle stretch at no cost.
- **The chain proof** covers every range from genesis to some range end. The prover folds each range's proof
  onto it as soon as the range is proven. A range's own proof is never sent to a node or stored by one.
  Every node keeps one chain proof, which each later one it takes replaces (under a proof ahead, once its
  proven chain reaches that proof's end, 8.5), and the 32-byte digest of every range of its proven chain.
- **An interval** is the ranges of one reply: at most `MAX_INTERVAL_ENTRIES` entries, with caps on its ranges
  and their transactions (8.5). A node refuses a reply with more.

```
output(chain proof at range n) = fold(output(chain proof at range n-1), digest(range n))
```

A node that verified one chain proof keeps its 32-byte output, and checks the next from that and the digests
of the ranges in between. It derives those digests from the ranges' entries; for a proof that ends more than
a reply ahead it is given them first, and checks each range against its digest as it takes it (8.5). It never
verifies the entries from genesis again.

**Stored** (5.1). A range is `proven_ranges[after] = (last, last_height, num_txs, num_entries, digest)`, 120
bytes. A chain proof is `(format, last, last_height, output, proof bytes)`: one row, replaced as the chain
proof advances. On disk every write of these is synced: they are written with the state they authorize (8.5
step 6) and dropped with the blocks they cover (8.6). A range's row holds its digest for as long as the range.

(A departure. The implementation design has a node keep a chain proof as a checkpoint once per interval, to
serve a sync an interval a reply and to fall back to after a reorg, and the digests of the ranges since the
checkpoint before its last alone. The code keeps no checkpoint. A sync needs none, since a node takes ranges a
reply at a time under one proof that ends past them (8.5, "A proof ahead"). Nor does a reorg: the prover
proves twice the time finality takes behind the head (8.9), so none is expected to
revert a proven block, and 8.6 says what a deeper reorg costs. The code
keeps every range's digest in their place. The digests tie a node's ranges to its proof, however far ahead
that proof ends: with them it serves the ranges after any range end below its chain proof's (8.5), and after
any reorg the ranges below the fork stay (8.6). The cost is 32 bytes a range.)

**Extending the proven chain** (`Node::extend_proven_chain`). A node extends its proven chain by a
listing (8.5) whose first range starts where that chain ends, over blocks of its current chain that it
already holds: what a prover gives its own node, range by range (8.9). It takes nothing on trust:

- The proven chain must end on the current chain: once a reorg reverted that end, no listing extends it until
  the reverted ranges are dropped (8.6). Each range must end at a block of the current chain above the range
  before it.
- It derives the entries from the keys each block lists, for its covered transactions (8.2). The
  node executed those blocks, so it verified the signatures of these transactions or a proof of them.
- A range with no entry, and a listing of more than `MAX_INTERVAL_ENTRIES` entries or
  `MAX_INTERVAL_TXS` transactions (8.5), are refused.
- **A range's digest** is the output of the root of its proof tree (8.1) over its entries in chain order and
  block order: they are stably partitioned by scheme, in the order of the schemes' tags, each part in its
  order; each non-empty part is proven in a subtree of its own, of its scheme's leaves and leaf folds and the
  fold; and the subtrees' roots, in that order, are folded from the left by the fold. With two parts the root
  is the fold of the two subtree roots, which is how two proofs combine; with one part it is that subtree's
  root (`authorization_tree::root_output`). A leaf fixes its scheme's tag in the key hash it computes, so an
  entry given under another scheme falls in another subtree, whose root no proof has.
- It folds each range's digest onto the output its proven chain ends with: that of its chain proof, with the
  digests of the ranges after it when that proof ends below the proven chain's end (8.5), or the digests of
  every range from genesis if it holds no chain proof (8.6).
- The proof must verify for the result, under the node's verifier (8.8) and in its format. Then one write
  holds the ranges with their digests and the new chain proof. A refused listing writes nothing.
- No signature is dropped here: the node verified these transactions itself. A node set to replace them does
  so later (8.7).

**The verdict comes later.** Verifying a proof is the slowest step of taking a listing and the only one
that reads nothing of the node, so the node does not do it while it handles an event: every other peer would
wait for it. Everything before the proof is checked when the listing arrives. The node then keeps what it
derived, asks for the proof to be verified with the output it computed (`Action::VerifyProof`: the service
runs the verifier on a thread of its own), and goes on. When it is told the verdict (`Node::on_proof_verdict`)
it writes, if its chain is still the one the listing was derived on:

- The proven chain must not have changed since (another listing extended it, a reorg cut it, a prover took it
  back), and each range must still end on the current chain. Otherwise nothing is written, at
  no cost to whoever sent the listing: its proof verified.
- A proof that does not verify disconnects the peer that sent it, if it is still connected. A peer that left
  meanwhile changes nothing else: a listing whose proof verifies is written whoever sent it.
- While a listing, or the proof a peer sent with its digests (8.5), waits for its verdict the node asks nobody
  for proven ranges, so at most one proof of a peer over blocks the node holds is being verified at a time.
  The sync of an interval (8.5) is not held back by it and has a proof of its own, one at a time: it does not
  end before the verdict, even if its peer leaves. So at most two peers' proofs are being verified at once.
  If one proof's ranges are written first, the other's are not: the proven chain changed under them. A
  prover's own node may be given a listing before the last one's verdict.
- The wait has no deadline: no peer owes anything. A node that stops before the verdict wrote nothing, and
  asks again when it starts.

The node keeps in memory where its proven chain ends, and rebuilds it from its rows at a start.

An interval is how much a node holds in memory before it knows the signatures were there: it executes the
whole interval and holds it, with the state it reaches, until its proof verifies or its digests match, and
loses it to a bad reply or a crash. The design takes `MAX_INTERVAL_ENTRIES` = 262,144, to be tuned once
execution speed is measured. An interval is one reply, so no listing spans replies. Ranges that reach further
than one reply before the end of a peer's chain proof come without that proof, and are taken under it once it
is verified (8.5, "A proof ahead").

### 8.5 Sync

| Request | Reply |
|---|---|
| `GetProvenRanges(after)` | The range ends from `after` to the end of the replier's chain proof; and that proof. Where one reply does not hold those ranges: the first of them, without the proof |
| `GetRangeDigests(after)` | The digest of each range from `after` to that same proof; and the proof |
| `GetBodies(tx hashes)` | Covered transactions, without signatures (8.7) |

**The reply to `GetProvenRanges`** is nothing, a listing, or ranges without a proof. A listing is:

- each range, in chain order, as its last block's hash. A range starts after the one listed before it, the
  first after `after`. The asker derives the entries from the blocks' transaction lists (8.2);
- the proof's format tag and its bytes. The proof ends at the last range listed.

A listing holds at least one range and a proof, which is never empty, at most `MAX_PROVEN_RANGES_PER_REPLY` =
8,192 ranges (*provisional*, 8.11), far under the one range per entry that the entries allow. At its largest a
reply is about 2.4 MB, nearly all of it the proof. The blocks of its ranges hold at most `MAX_INTERVAL_TXS` =
524,288 transactions, twice `MAX_INTERVAL_ENTRIES` (*provisional*, 8.11): an uncovered transaction adds no
entry, so the entries do not bound what a node reads or fetches for one reply. No field states their number.
The asker counts them from the transaction lists, and stops at the block that passes the cap. It is a bulk
message.

**Ranges without a proof** are ranges as a listing has them, under the same caps: the proof that covers them
ends past the last of them. A one-byte mark after the ranges says whether a proof follows.

**The reply to `GetRangeDigests`** is nothing, or the digests (8.4) of the ranges from `after` to the proof,
in chain order, with the proof's format tag and its bytes: at least one digest and at most
`MAX_RANGE_DIGESTS_PER_REPLY` = 1,048,576 (*provisional*, 8.11), about 34 MB at its largest. It is a bulk
message.

**Serving.** A node answers from its storage (5.1):

- `after` must be a block of its current chain. The listing ends where the node's chain proof
  ends, which must be past `after`.
- The node must hold the bodies of the blocks after `after`: `after` is no lower than the last block of the
  ranges the pruning pass deleted or is inside (`bodies_end`, 5.6). An asker that lacks those blocks
  would fetch their bodies from this peer and find none. One that holds them needs no body, but the
  request does not say so: it takes the ranges below that block from a node that kept the bodies.
- It follows the ranges from the one keyed by `after` until one ends where that proof ends. Each must go
  forward on the current chain and none may pass the proof's end.
- If any of that fails it answers nothing.
- If the ranges up to the proof would pass a cap of a reply (its ranges, their transactions,
  `MAX_INTERVAL_ENTRIES` entries, or the `MAX_INTERVAL_BLOCKS` blocks of an interval a node syncs), it sends
  those that fit, from the first, without the proof: a listing must
  end where its proof does, and the asker refuses one of more entries as its sender's fault. A first range
  that alone passes the cap on blocks is sent all the same, for an asker that holds its blocks; one that
  alone passes another cap is answered with nothing.
- `GetRangeDigests(after)` is answered from the same rows: the digest of each of those ranges, up to the same
  proof, two reads a range (its row, and the current chain's block at its end). With a range missing on the way, or more than `MAX_RANGE_DIGESTS_PER_REPLY`
  ranges before the proof, it answers nothing.
- None of these answers carries a penalty. A request costs the replier at most the reads of one reply, and of
  the range that would pass it. Requests are not limited per peer yet.
- A `ProvenRanges` or `RangeDigests` reply nobody asked for is ignored.

**A proof ahead** (`ProofAhead`). A node sent ranges without a proof takes none of them yet. It asks the same
peer `GetRangeDigests(after)`, with `after` the end of its proven chain:

- It folds the digests onto the output its proven chain ends with (8.4) and has the proof verified with the
  result, off the event loop like any proof (8.4). Until the verdict it fetches, executes and writes nothing.
- A proof that verifies fixes every range up to its end, since its output commits to each digest in turn. The
  node keeps the proof and the digests in memory, as its **proof ahead**, for that peer's ranges.
- From then on it takes that peer's ranges a reply at a time, whether a reply carries a proof or not. It
  derives each range from its own blocks as for a listing (8.4), and the digest it derives must be the one
  the peer gave for that place. Ranges that match are written at once, and no proof is verified for them. One
  that does not match is the peer's fault (`NotTheDigestSent`): it gave both the digests and the ranges. A
  reply that lists past the proof's end, as that of a peer whose chain proof advanced meanwhile, is taken
  up to that end.
- Until the proven chain reaches the proof's end it ends at a range with no chain proof. There the proof
  becomes the node's chain proof. Until then the node keeps the chain proof it held where it started, and
  serves the ranges up to that one's end alone.
- The proof ahead goes when its peer leaves, when the proven chain changes otherwise (a listing extends
  it, a reorg cuts it, a prover takes it back), when a range of its peer is not its digest's, and when
  another peer's proof ahead, once verified, replaces it. It is not kept across a restart. The node then
  asks again from where its proven chain ends, and the next digests fold onto the output there, which it
  computes from the chain proof it holds and the digests of the ranges since (8.4).
- Nothing else its peer does makes the node verify that proof a second time. When the peer, asked for
  ranges, gives none the node takes under the proof, the proof stays, **stalled**: the peer lists nothing,
  as after a reorg of its own that took the proof; it does not answer in time, after which it is not asked
  again until it does; it lists ranges the node does not take, as those of another fork; or the interval it
  lists is not committed. The ranges the peer gives later are taken under the proof as before, and the
  stall ends with the first of them. A stall changes only what a prover is told (8.6). A request the peer
  left unanswered earlier does not stall the proof while the node syncs an interval from it: that sync asks
  by its own requests.
- A peer with no digests to give answers nothing, at no cost, and another peer is asked.

(A departure. In the implementation design a reply is one interval with the proof that ends it, a checkpoint.
A node keeps none here (8.4), so the proof is verified first, with the digests, and the
ranges follow under it a reply at a time. Nothing unverified is written, and what a node holds in memory
before it is checked is still one reply.)

**Asking, for blocks the node holds.** A node with a verifier (8.8) keeps its proven chain up with
what its peers list, over blocks it already holds and verified by their signatures:

- **When.** On a tick, if it is synced (3.7), holds blocks past its proven chain's end, and waits for no such
  reply: it sends `GetProvenRanges(after)` to one peer, with `after` the end of its proven chain. One request
  at a time.
- **Whom.** The peer asked longest ago, the lowest ID among equals, and not before
  `PROVEN_RANGES_ASK_INTERVAL` has passed since it, or any peer at its address, was last asked: a peer that
  reconnects is a new peer to the node, and waits like one that stayed. A peer whose listing extended the proven chain is asked again at once, itself and
  before any other: a reply is one interval, and more may follow. A peer that let a request pass its deadline
  is not asked again until its answer comes or it reconnects: a reply names no request, so a second request
  to it could be answered by the first one's listing.
- **The reply.** The listing extends the proven chain if it holds (8.4): the node derives the entries from its
  own blocks, and takes nothing on trust. Its proof is verified off the event loop, and the listing is written
  with the verdict (8.4, "The verdict comes later"). Ranges without a proof wait for the peer's digests, and
  are written under the proof those verify ("A proof ahead"); that peer is asked again at once after each
  reply it extends the proven chain by. A reply that is wrong whoever reads it disconnects its sender: a proof
  of another format, a range with no entry, more than `MAX_INTERVAL_ENTRIES` entries or `MAX_INTERVAL_TXS`
  transactions, a proof that does not verify, or a range that is not the one its digest names. One the node
  cannot take for a reason of its own costs nothing: the listed blocks are not on its chain (the peer may be
  ahead, or on another branch), its proven chain moved since it asked. A reply that lists nothing costs
  nothing either.
- **No answer.** After `PROOF_REQUEST_TIMEOUT` the node gives the request up, with no penalty, and asks
  another peer. The digests have `INTERVAL_REPLY_TIMEOUT` to come: theirs can be a bulk reply. The reply that comes later is ignored, whatever it lists, and the peer can then be asked
  again. A request to a peer that left is forgotten with it.
- The node keeps the signatures of these blocks, which it verified itself, unless it is set to replace
  them (8.7).
- **Every node of the devnet**, a pruned one too, has the verifier of the standard format, so it asks. A
  miner is no node and has none.

**Syncing an interval** (`interval_sync`), for blocks the node does not hold yet.

1. Ask for the ranges after the node's last. The listing names the block the interval ends at.
2. Fetch and validate the headers up to that block and each block's transaction list (section 3). There must
   be at most `MAX_INTERVAL_TXS` transactions and `MAX_INTERVAL_ENTRIES` entries, and at least one entry in
   each range.
3. Fetch covered transactions as bodies, each of which must hash to the transaction hash its block's list names, and the rest whole.
4. Execute the interval's blocks in memory, running the authorization check (8.3).
   Nothing is written, relayed or served. The node's state still holds the delayed transfers that the
   interval's blocks released, always from the front of the queue, so the node remembers up to where, and a
   block does not step over them again.
5. Derive the entries from the blocks' transaction lists (8.2), fold them into range digests onto the output
   the node holds, and verify the reply's proof.
6. It verifies: write the interval's state, its ranges and the proof in one write. It fails: discard the
   interval, disconnect the peer that sent the reply, and ask another. With no peer left, fetch the signatures.

(The implementation design lists the headers before the ranges. The code asks for the ranges first, so that
it fetches the headers of one interval and no more; what a node accepts is the same.)

(A second departure: the code verifies the proof of step 5 off the event loop, and writes when the verdict
comes. A proof takes about a second to verify (8.1), during which the event loop serves no peer if it
verifies there. Whether the listed keys authorize a block's transactions depends on the state before it, since
the policies in force are in it (8.3), so the blocks are executed first, as the steps say, and
the state they reach is kept in memory until the verdict. The rules a block must meet whatever the state
(4.1) are checked as each block is executed: an interval with a block that breaks one is not taken, and no
proof is verified for it.)

(Under a proof ahead, above, the proof was verified before step 1: step 5 compares each range's digest with
the one the peer gave, and step 6 follows at once.)

- A peer cannot invent transactions: the blocks are on the validated header chain and the bodies hash to the
  hashes the headers commit to. For one interval, in memory, the node takes only the signatures on trust.
- The peer that listed the ranges sent the proof, so a failure is that peer's.
- A peer that does not answer holds the sync back for `INTERVAL_REPLY_TIMEOUT`, once; the next peer is then
  asked.

In the code:

- **When.** A peer's `Handshake` claims more work than the node holds (2.1 step 5). If the node has a verifier
  and its proven chain ends at its head, as for a new node at genesis or one that has synced every block so far
  from proofs, it asks that peer for the ranges after its head, in place of headers. Otherwise it syncs by
  signatures (section 3), and asks for ranges once it is synced, over the blocks it then holds (above).
- **The order.** The listing first, since it names the block the interval ends at; then the headers up to that
  block (`GetHeaders` with it as `stop_hash`, a further page only after a full one), each held to the rules
  of a synced header (3.5);
  then each block's transaction list, held to the header's commitment (2.5); then the transactions, a covered
  one as its body (`GetBodies`) and another whole by its entry (`GetListedTxs`, item 35), the copy signed by
  the keys its block lists, at most 512 of each awaited at once. A transaction the node already holds is
  not asked for (one fetched whole only when the node holds that copy), and an interval whose transactions it all holds is
  complete once their lists are in. The node counts the transactions as the lists come: past
  `MAX_INTERVAL_TXS` the peer is disconnected, and no more hashes are held. All of it comes from the peer that
  sent the listing, and is held in memory. A reply that brings nothing the node waits for does not move the
  deadline of what it does wait for.
- **Ranges without a proof.** If the listing comes without a proof and the node holds no proof ahead of that
  peer, it asks for the digests before the headers ("A proof ahead"). Once the digests are in and their proof
  is being verified, the node waits for the verdict with no deadline, and no other interval starts before it,
  even if the peer leaves. The sync ends with the verdict if the proof does not verify (the peer, if it is
  still connected, is disconnected), if the peer has left, or if the proven chain changed meanwhile. Otherwise
  the node fetches the ranges it was listed, and the intervals after them under the same proof: each is
  committed as soon as its blocks are executed and its ranges are those of their digests.
- **Executing, verifying and committing.** With every transaction held, the node applies the blocks in order
  to a copy of its state that lives in memory, each block reading the rows the ones before it wrote. Each
  transaction executes under the keys its block's list names, which the header commits to, a covered body and
  a copy fetched whole alike; a block that fails, on those keys or on another rule, is not taken, and the sync
  by signatures judges it. It derives the entries of each range from the listed keys (8.2). It folds the
  digests onto the output its proven chain ends with, and asks for the proof to be verified with the result,
  off the event loop (8.4, "The verdict comes later"), keeping the blocks and the state they reach in memory.
  Until the verdict the sync waits, with no deadline, and needs nothing more of the peer: if the peer leaves,
  the interval is still committed when its proof verifies. With the verdict, if the node's head and proven
  chain are still where the interval starts, one write stores every block with its AuxPoW, transaction list,
  index, bodies and entries (E3). It includes the state rows, undo records, `block_releases`,
  `transfer_status`, head, the ranges, each with its digest, and, where the proof ends at the last of them,
  the proof.

  For a covered entry reuse the stored signatures or proven mark. If the entry
  is new, store the listed signatures from the pool or a pending block, or a
  proven mark if neither holds them. For an uncovered entry store the
  verified signatures for the listed keys: no mark is ever written for one, since coverage follows from the
  listed keys alone (8.2).
  Entries for other keys stay in place. A reorg undoes the blocks as usual (4.6)
  and drops their ranges (8.6).
- **One at a time.** While an interval is being synced the node is not synced and produces no
  block (3.7), and a peer that claims more work meanwhile is not synced from yet: those peers are asked when the
  interval ends. A peer that announces a block on headers the node does not hold is not synced from yet
  either, and is asked then too, whatever work it claimed: a sync started now would move the head the interval
  starts at, and the interval, fetched for minutes on a long chain, would be discarded at its verdict.
  No interval starts while a sync by signatures is under way with any peer, since that sync moves the head the
  interval would start at; such a peer is synced from by signatures too. A sync that waits for a block its peer
  pruned (3.5 step 4) moves nothing: an interval starts beside it, and it goes on waiting until the interval ends. The interval's peer is asked for no
  headers but the interval's. After an interval the same
  peer is asked for the next while it holds more work than the node, or announced a block meanwhile.
- **Another peer before signatures.** A peer that gives no interval starting at the head declines it, with no
  penalty: it lists nothing, not in time, or an interval the node does not take (the first and last rows
  below). The next peer that holds more work, or announced a block, and has not declined is then asked, in
  the order of the peer IDs, while the peers that declined wait. Only once every such peer has declined does
  the node sync by signatures, from all of them. A decline holds for the head the interval started at, while it is
  the head: one that moves forgets them all, and a sync that ends after the head moved off its start records none. A peer disconnected for a fault (the other rows) is gone, and the next is asked the same
  way. So a node syncs by signatures only when no peer gives it an interval, or once
  `MAX_INTERVAL_SYNCS_PER_HEAD` syncs of an interval counted at one head. Every sync counts, however it ended, but
  one that an empty listing ended within `EMPTY_LISTINGS_FREE_SECS` of the first at that head: a pruned node
  lists nothing at once (5.6), and any number of them may be asked before a node that holds the bodies. So a
  peer that connects again and again, claiming more work, holds the sync by signatures back for at most that long
  and that many syncs after it.
- **What ends it.**

  | What happens | The node |
  |---|---|
  | The peer lists nothing, or not within `INTERVAL_REPLY_TIMEOUT`; it sent ranges without a proof and has no digests to give | Asks the next peer, by signatures once every peer declined ("Another peer before signatures"). No penalty |
  | A proof of another format; a range with no entry; more than `MAX_INTERVAL_ENTRIES` entries or `MAX_INTERVAL_TXS` transactions; a proof that does not verify, with a listing or with digests; a range that is not the one its digest names | Discards the interval and disconnects the peer |
  | A header, a transaction list or a transaction that breaks the rule a synced one is held to | The penalty of that rule (4.8): disconnects, or bans for an invalid signature |
  | The peer stops answering after its listing (`INTERVAL_REPLY_TIMEOUT` for each reply, the digests included) | Disconnects it, as a peer that owes a sync reply (3.7), and asks the next peer |
  | The peer's headers stop short of the listing's end; it no longer holds a listed block or transaction; the interval has more than `MAX_INTERVAL_BLOCKS` blocks; a block of it breaks a rule of validity; the node's head moved meanwhile | Discards the interval: the peer declines it, and the sync by signatures, once no peer gives an interval, judges the block. No penalty |

  In every case nothing of the interval was written.

### 8.6 Reorgs

- A reorg below the end of a range drops that range and every range after it.
- The node keeps the ranges below the fork: their digests still hold. It asks for the ranges after the fork,
  derives their entries from the new blocks' transaction lists, and verifies the new chain proof from the kept
  digests and the new ones. So a reorg costs the reverted ranges.
- **The prover's lag makes such a reorg rare.** A block enters a range once `RANGE_DEPTH` blocks are above it,
  by default those of twice the time finality takes (8.9). The prover does not ask whether the finality
  windows decided a block, and they can lock or halt (4.10), so a deeper reorg is not ruled out, and the rest
  of this section says what one costs.
- The prover keeps every signature, and the chain proof at every range end of the last `PROVER_REORG_DEPTH`
  blocks, and at the last range end at or before them: a range can be longer than that
  depth, and this way a fork within it always has a range end to resume from. It resumes from the range end
  before the fork and proves only the reverted ranges again. A deeper fork costs the same while the prover
  holds a proof at the range end before it; below every proof it holds, it goes back to its node's chain
  proof, or to genesis if the reorg took that one too ("In the prover", below). The depth counts from the
  head, so it holds more than the last proof only where it is larger than `RANGE_DEPTH`.

**In the node.** The write that disconnects a block (E5) also drops the affected
ranges and proofs. Proven marks stay with their entries (8.7).

- A block above the proven chain's end takes nothing.
- Otherwise the range that holds the block goes, with every range after it;
  so does the chain proof if it ends at or above the block.
- The ranges below the fork stay, each with its digest: a node keeps the digest of every range (8.4).
- After the drop the proven chain may end at a range with no chain proof at its end. The next listing, or the
  next digests a peer gives (8.5), folds onto the output there: the digests of every range from genesis, one
  read a range, or, where the chain proof ended below the fork, that proof's output with the digests of the
  ranges since (8.4). A node left with no chain proof lists nothing until it holds one again (8.7).

**In the prover** (built: `chain_proof_window`). It holds the chain proofs in memory, and forgets those below
the window each time its node keeps a range's listing, by the head as it is then. When its node's proven chain goes back, it drops its ranges and the proofs above
the new end:

- If it holds the proof at that end, it folds the next range onto it.
- Otherwise it reads the proof from its node, if the node holds one there, as after a start. The window then
  holds that proof alone.
- If the node holds none there because it takes a peer's ranges under a proof ahead (8.5), the prover drops
  its ranges and waits (`ProvenEndProof::Ahead`): the node holds that proof once its proven chain reaches the
  proof's end, and the prover goes on from there. It does not wait for a stalled proof ahead, whose peer
  gave no range when last asked.
- Otherwise neither holds one, as after a fork below everything in its window, a reorg of proven blocks soon
  after a start, a start after such a reorg, or a proof ahead that went or stalled before the proven chain
  reached its end (8.5).
  The prover has its node take the proven chain back to the end of the chain proof the node holds, or to
  genesis without one (`rewind_proven_chain_to_held_proof`), reads that proof as above, and proves the ranges
  after it again. After a proof ahead that is where the node started from; after a reorg that took the
  chain proof it is genesis (8.11).

The window is not kept across a restart (8.11), and a proof read from the node replaces what it held: it
holds the proof the prover last read from its node, and those it made since.

### 8.7 What a node keeps and serves

- One chain proof, about 1.2 MB, and a row a range, in place of about 7.9 KB a covered signature.
  A transfer to one recipient without metadata has a 113-byte body.
- It serves the bodies it keeps, and the ranges and digests up to the end of the chain proof it holds, with
  that proof, within the caps of a reply (8.5). It lists no range past that end, and nothing without a chain
  proof (8.6). A node that prunes bodies lists no range over blocks whose bodies it deleted (8.5,
  "Serving"): a node that asks for one takes it from another peer. A chain of more ranges than
  one reply of digests holds cannot be synced from genesis by proofs (8.11).
- It cannot serve signatures it never held or has replaced. Uncovered transactions and the newest blocks need a
  peer that kept them.

**Replacing signatures** (`NodeConfig::replace_proven_signatures`). A node
can replace signatures covered by its proven chain (8.4, 8.5).

- On each tick the node resumes at the last range end it reached. It reads
  whole ranges until it has read `REPLACE_SIGNATURES_TXS_PER_TICK` transactions
  or reached the proven chain's end. In one write it replaces each
  covered entry's signatures with a proven mark holding the hash of the block
  that range starts after (5.1). Each restart scans from genesis, so enabling
  replacement also covers earlier ranges. If a reorg or rewind moves the
  proven chain's end behind the scan, the scan resumes at the new end.
- Replace only the `txs` entry for the hash and signer keys the covered block
  lists. Every block sharing that entry uses the mark. The body and entries
  for other keys stay unchanged. Skip entries already marked.
- Replacement is local and leaves blocks and state unchanged. A devnet node replaces
  by default. `--keep-signatures` disables replacement.
  A prover's node (`spq-prover prove`) always disables replacement so it can
  prove reverted ranges again after a reorg (8.6).
- Uncovered entries keep their signatures. The node's verifier says which those are (8.2), so a
  node without one replaces nothing.
- It replaces only in the ranges whose last block is past the number of newest
  blocks the retention keeps signatures for, and below the first undecided
  block (5.6): a range goes whole. A scan starts past the ranges whose bodies
  the node deleted, and a node that deletes signatures and bodies at one depth
  scans none.
- A prover takes blocks into ranges once they are `RANGE_DEPTH` deep (8.9).
  A deep reorg can drop a proven range (8.6). Its marks stay with their entries.
  The node skips a proven entry when returning transactions to the pool (E6).
  A newly verified signed copy replaces the mark for its keys only if no
  block on the current chain includes the transaction hash (E1). If proof
  sync has already included the transaction, a late reply leaves the mark in place.
- The node processes a `Txs` reply in order and batches restored signatures in
  one durable write. It commits the batch early before validating a pending
  block whose parent and transactions are ready, completing an interval, or
  penalizing the peer. It batches subsequent restorations the same way and
  commits any remaining ones at the end of the reply.
- A node syncing by signatures (section 3) receives `NotFound` for a proven
  entry and asks the block's other announcers, if any. A node without a
  verifier needs a peer that kept the signatures (8.11).
- RocksDB gives the signatures' space back as it merges its files.

**Bodies.**

| RPC | Response |
|---|---|
| `GetBodies(List[tx_hash])` | `Bodies(List[body])` + `NotFound(List[tx_hash])` |

- At most `MAX_TX_HASHES_PER_REQUEST` hashes per request, as `GetTxs`, so a reply is at most 32 bodies of
  `MAX_TX_BODY_BYTES` each. The reply is a bulk message.
- Any node serves bodies from `tx_bodies`, `pool` or `held_for_pending`, including
  bodies whose entries are all proven. The requester checks the body against
  its requested hash.
- A proven mark suffices for block execution (4.2). Only a signed copy can
  enter the pool or answer `GetTxs` or `GetListedTxs` (2.3).
- During proof sync the node asks for covered bodies it lacks (8.5 step 3).
  It ignores an unsolicited `Bodies` reply.
- A file of another format version is refused before anything in it is created or deleted, so no row is
  migrated. The marker checks the version at open. Decoding row contents happens on read (see the
  storage format description above).

### 8.8 A verifier in every node

The prover builds on a nightly toolchain and nodes on stable, so the verifier must not need the prover's code.
It needs, per proof format, the fold circuit's preprocessed root, the hashes of its circuits (a leaf and a leaf
fold per scheme it proves, and the fold), the column sizes and the proof-system configuration. They are pinned as constants in the node, keyed by the format tag, and
a test on the prover's side checks that the circuits still give them. The verifier then depends only on the
proving library's verifier crates, which build on stable.

In the code (`starknet-pq-proof-verifier`):

- **The config of a format** (`ProofFormat::config`) holds its leaves, one per scheme it proves in the order
  of the schemes' tags, each with its signatures per leaf and the rows it is padded to, the rows every fold is
  padded to, and the FRI parameters. A verifier refuses a config with no leaf, a leaf of no signature, or
  leaves out of tag order (`InvalidLeavesError`). The layout of a proof and its commitment config follow from them, by the
  proving library's own function, so they are not pinned a second time.
- **The keys of a format** (`ProofFormat::circuit_keys`) are the hashes of each leaf circuit and its leaf
  fold circuit, in the config's order of leaves, the fold circuit's hash and its preprocessed root. Only building the circuits gives them.
  `test_the_pinned_insecure_test_keys_are_those_of_its_circuits` and
  `test_the_pinned_standard_keys_are_those_of_its_circuits`, in the prover workspace, build each format's
  circuits and compare. The standard one takes about 26 GiB, more than a CI runner has, so it is ignored
  by default. The optional full prover run in `README.md` includes it. Changing a circuit or config
  changes the keys. Changing the proving revision can also change them. The pinned-key tests detect
  these changes. Changed keys are a new format, unless no network runs the old one.
- **One revision.** The stable workspace and the prover workspace name the proving repo at the same revision,
  each in its `Cargo.toml`.
- **A list with an entry of a scheme the format proves no leaf of** has no output and no proof
  (`VerifyError::UnprovenScheme`).
- **A proof of the prover, checked on stable.** A proof of four signatures, one of each scheme, under the insecure
  test format is committed with the crate. Its tests verify it with the pinned keys, and refuse it for other entries, for an
  entry under another scheme, with changed bytes and under the standard format; a test of the prover workspace checks that the prover still
  makes those bytes.

### 8.9 The prover

A prover is a node that does not mine. It follows the chain, proves ranges and keeps the chain proof. It is not a
protocol role: it is trusted by no one, and any node may run one.

- **Closing a range** (built: `range_policy`). The next range starts after the previous one's last block, or
  after genesis. Only covered signatures count toward `RANGE_MAX_SIGNATURES`, those of every
  proven scheme alike. The prover adds
  blocks once they are `RANGE_DEPTH` deep: by default the finality depth of the testnet (5.6), twice
  the time finality takes, so that a block is final well before it is proven (8.6). The depth is a number of
  blocks, so a network of another block interval sets its own. The prover closes the range when it reaches the signature
  threshold or spans `RANGE_MAX_BLOCKS` blocks, provided it has at least one covered signature.
  If the block threshold (at most 1,024) passes without one, the range stays open until a
  block brings one (8.4). A range is proven in a subtree per scheme it holds signatures of, each padding its last leaf
  (8.1), so a range with few signatures of a scheme pays a whole leaf of it: the policy neither counts nor
  weights signatures per scheme, since a devnet's accounts take the schemes in turn, so a range of
  `RANGE_MAX_SIGNATURES` holds signatures of each, and a per-scheme threshold would only hold a range
  open longer.
  A range closes before a block that would take it over the worker limit of 16,384 covered
  signatures. No range splits a block, so the prover stops with `BlockOverSignatureCap`
  at a block that holds more. Even if every signature is covered, the
  [default block bound](#62-choosing-the-transactions) stays below the worker limit.
- **Proving on several machines** (built: `spq-prover work`, `worker_pool`, `worker_protocol`). One proof
  hardly speeds up past 16 threads, so a prover gives its ranges to **proving workers**, each on a machine of
  its own. A worker has no node and no chain. It connects to the prover, proves the ranges it is given, one at
  a time, and sends each proof back; it also folds proofs the prover gives it into one.
  - The prover gives each closed range, as its signatures (each a transaction hash with a key and its
    signature), to the first worker that is free, and goes on with the ranges after it.
  - A worker whose connection fails, that breaks the protocol, or that stays silent past a range's deadline
    (10 minutes and 30 seconds per signature) loses the range to another worker. A worker on a machine that
    can be taken back therefore costs one range's work at most.
  - A range the prover no longer wants is cancelled on its worker, which stops at its next signature.
  - Nothing between a prover and its workers is authenticated or encrypted. Whoever takes a worker's proof
    verifies it, so a false worker can waste the prover's time and nothing else; it does see the signatures
    of the ranges it is given, which are public. A worker of another proof format is refused when it connects.
  - The prover's address for workers holds at most 64 connections, greeted or not: one past that is closed as
    it is accepted, so a flood there cannot take the file descriptors of the node beside it. A connection
    that does not greet within 30 seconds is closed, and so is a worker that waits 10 minutes for a job with
    nothing said: a worker dials again, so an honest one loses nothing. A job that a worker does not take off
    the wire within 60 seconds goes to another worker.
- **Following the chain** (built: `chain_prover`). The prover looks at its node's chain every second. It takes
  each block at least `RANGE_DEPTH` deep into the open range, reading the block's transactions with their
  signatures from the node, and gives each closed range to the workers, up to `--ranges-in-flight` at once (16 by default, at most 1,024).
  - **The chain proof.** The proofs come back in any order and are folded in chain order: the chain proof that
    ends at the first range is that range's proof, and each later range's proof is folded onto it by a
    worker, one fold per range. A fold goes ahead of the ranges that wait for a worker, and still waits
    for one to be free; the prover does not wait with it, and goes on watching the chain and taking blocks
    meanwhile. After each fold the prover gives its node a listing of that one range with the
    new chain proof (8.4). The node verifies it as it would a peer's, and stores it.
  - **The chain moving.** The ranges go on only from the end of the node's proven chain and on its current
    chain. When a reorg takes a block from under them, or the node refuses a listing because it no longer
    starts at the proven chain's end or a range of it no longer ends on the current chain, the prover drops
    every range it has, cancels them on the workers, and starts again from the end of the proven chain. A
    listing refused because the proven chain's end itself left the chain is the next case.
  - **The proven chain's end off the chain.** No listing extends a proven chain whose end a reorg reverted
    (8.4). The prover checks that end at every look: while it is not on the current chain the prover drops its
    ranges, reports the state once, and waits until the end is on the chain again or the node has dropped the
    reverted ranges (8.6).
  - **The transactions of a range.** A range is listed whole, and the blocks of a listing hold at most
    `MAX_INTERVAL_TXS` transactions, covered or not (8.5). A range with a covered signature closes before
    a block that would exceed this limit. Without a covered signature the range cannot close.
    If the next block would exceed the limit, the prover stops with `RangeCannotBeListed` and
    the block's height.
  - **A range that fails.** If the backend returns an empty proof or more than 2 MiB for a range or a fold,
    the worker reports `ProvingFailed`. The prover verifies each proof a worker returns before using it.
    A range that was not proven, or whose proof does not verify, is given to the workers again, and a
    fold that failed is tried again with the range's proof kept, each after 30 seconds. Either costs that one job:
    the ranges after it keep their proofs and wait their turn. A listing the node refuses for a reason other
    than the chain moving is a fault of the prover itself: logged, and every range started again after 30
    seconds.
  - **After a restart** the prover reads the chain proof to fold onto from its node, if the node holds one
    where its proven chain ends. After a reorg, and after a start where the node holds none there, it resumes
    from where the node's proven chain then ends: from the proof it holds there, or the one its node holds
    there, and otherwise from the end of the chain proof the node holds, or from genesis without one (8.6).
  - **What it needs of its node.** The prover gives the node its format's
    verifier. It reads the signed copies for the keys each block lists
    (`Storage::block_copies`, item 35). If the node synced a block from proofs
    and holds a proven mark, the prover cannot prove that block from bodies
    alone. It closes the open range if it contains signatures and reports
    where it stopped. An existing chain proof must match the prover's format
    for folding. A different format stops the prover with an error.
  - **Coverage.** The prover takes which transactions a proof covers from its format's verifier
    (`ProofVerifier::proves_scheme`), as every node does (8.2): under both formats, every
    transaction. It sends the workers no signature of a transaction that is not covered.
  - The process: `spq-prover prove --workers-listen ADDR`, with `spq-devnet run`'s flags for its node. It
    proves nothing itself, so without a worker nothing is proven.
- **What a prover computes once** (built: `tree_circuits`, `stwo_backend`). Every proof of a circuit opens the
  same commitment to the circuit's fixed columns (its preprocessed trace: the wiring of its gates and the lookup
  tables). A prover makes it once for each of its circuits when it starts (seven under the standard format,
  since a 128f leaf shares its leaf fold with its 128s counterpart; nine under the test format), with the
  FFT twiddles of the largest one's trace size, which serve the smaller ones too, and each proof borrows
  them; the proofs are the same bytes as when each made its own.
  At the test format a proof takes 6 to 12% less time for it (on 4 cores: 2.45 s to 2.30 s
  a proof built for AVX2, 4.7 s to 4.1 s built for no target CPU). The commitments are held as long as
  the prover: about 34 GiB at the standard format with the two 128s leaves alone, and about 21 GiB more
  with the 128f leaves, by the peaks ("Memory" below).
- **Building it for the machine's CPU.** The proving backend compiles its AVX2 and AVX-512 code only when the
  build's target has them. `prover/.cargo/config.toml` therefore builds x86-64 for `x86-64-v3` (AVX2): without a
  target CPU a proof takes 1.8 times as long (4.1 s against 2.30 s, same machine and format, both with the
  commitments kept). On a machine
  with AVX-512, `RUSTFLAGS="-C target-cpu=native"` takes a further fifth off (1.87 s), for a binary that runs
  only on such a CPU. An aarch64 build needs nothing.
- **Memory.** About 127 GiB to prove a range at the standard format, whatever its schemes, so a worker needs
  a machine of about 256 GB: 126.4 GiB at the peak proving two SLH-BLAKE2s-128s leaves, and 119.1 GiB two
  SLH-DSA-SHA2-128s ones, with the four leaves committed, on a 32-vCPU AMD machine (the cgroup, page cache
  included, 126.7 GiB; on a machine of 128 GB, 116.5 GiB allocatable, the worker was killed at 124.3 GiB).
  With the two 128s leaves alone it was 98.8 GiB for four SLH-DSA-SHA2-128s leaves, the same at every leaf,
  and 105.4 GiB for two leaves of each scheme. That is the circuits' commitments, 34 GiB with the two 128s
  leaves and about 21 GiB more with the four, and one proof's column buffers. The proving library keeps the
  buffers a proof gives
  back in a pool shared by every circuit of the tree, by exact size; leaves and folds use mostly different
  sizes, so a pool kept across proofs holds the buffers of each circuit proven so far, and grew past 120 GiB.
  The prover clears it after each proof. Freed, the buffers would still stay in the process under glibc's
  defaults, which serve blocks below a threshold that rises to 32 MiB from arenas that keep freed memory:
  with the pool cleared and the two 128s leaves alone, four SLH-DSA-SHA2-128s leaves peaked at 116.8 GiB
  that way. So the prover's image sets `GLIBC_TUNABLES` (`prover/Dockerfile`): the threshold fixed at 1 MiB, so
  each buffer is mapped alone and unmapped when freed, and `hugetlb=1`, so it is on transparent huge pages
  and the next proof maps it again at little cost. Four SLH-DSA-SHA2-128s leaves proved in 70 s, against
  82 to 111 s with the pool kept and glibc's defaults, and 111 s with the threshold fixed alone. The huge
  pages need the worker machine's transparent huge page mode to be `madvise` or `always`; under `never`
  each proof faults its buffers in again on 4 KiB pages, at about the cost of the threshold alone. They
  also need a glibc that reads that mode correctly, 2.38 or later: the figures were measured on a newer
  glibc than bookworm's, and the image runs on trixie's 2.41, since bookworm's 2.36 can take `madvise`
  for no support.

### 8.10 Parameters

```
MAX_INTERVAL_ENTRIES    most entries of the ranges in one reply                      262,144
RANGE_DEPTH             blocks above a block before it enters a range                the testnet's finality
                                                                                     depth (5.6)
RANGE_MAX_SIGNATURES    signatures at which a range closes                           480
RANGE_MAX_BLOCKS        blocks at which a range closes                               360
PROVER_REORG_DEPTH      blocks back for which the prover keeps every chain proof     RANGE_DEPTH + 100
                        (and the last one at or before them), of the proof it
                        last read from its node and those it made since (8.11)
SIGNATURES_PER_LEAF     signatures one leaf of a scheme verifies; fixed per scheme   65 (SHA2-128s), 99 (BLAKE2s-128s),
                                                                                    33 (BLAKE2s-128f), 21 (SHA2-128f)
                        by the format tag
PROOF_REQUEST_TIMEOUT   how long a request for ranges over blocks the node holds     5 s
                        waits for its listing
INTERVAL_REPLY_TIMEOUT  how long each reply of an interval's sync may take, the      30 s
                        listing's included: a reply can be a bulk one, and one that
                        comes late loses the whole interval
PROVEN_RANGES_ASK_INTERVAL
                        how long before a node asks a peer, or another peer at its   10 s
                        address, for proven ranges again, after a reply that did not
                        extend its proven chain or none; after one that did, it asks
                        that peer again at once
MAX_RANGE_DIGESTS_PER_REPLY
                        most digests of one reply: the ranges a node can be given    1,048,576
                        between the end of its proven chain and that of a peer's proof
MAX_INTERVAL_BLOCKS     most blocks of an interval a node syncs from proofs          16,384
MAX_INTERVAL_SYNCS_PER_HEAD
                        most syncs of an interval that count at one head, before a    8
                        node syncs by signatures
EMPTY_LISTINGS_FREE_SECS
                        how long after the first sync of an interval at a head one    240 s
                        that an empty listing ends does not count
```

The values are a starting point. `MAX_INTERVAL_ENTRIES` is a protocol value: a node refuses a reply with more.
The range and prover values are the prover's own and do not affect validity.

### 8.11 Open questions

- **Does Testnet v1 need more than sync from proofs**, such as sync without replay? That needs a state root and
  execution in the proof, which this design does not have (7.2).
- **Executing before verifying.** By the steps of 8.5 a node runs one interval in memory before its proof
  verifies, and a bad reply costs that execution and one peer. The code does too: the entries follow from the
  transaction lists alone, but whether the listed keys authorize a block's transactions depends on the state
  before it (8.5). Whether `MAX_INTERVAL_ENTRIES` bounds this well enough is to be measured. The execution of
  an interval, up to `MAX_INTERVAL_BLOCKS` blocks, still runs on the node's event loop.
- **When a policy change takes effect**, and what it does to delayed actions. The check follows the state
  as it is at each transaction.
- **Proving faster than the network fills blocks.** Ranges are proven in parallel, but folding is serial: one
  fold takes about 24 s at the standard format on the devnet's e2-standard-32 workers (8.1; 10.8 to 12.8 s
  onto the chain proof on the n2-standard-32 workers it had before) and each needs the one before, so the
  chain proof advances by at most one range per fold, about 20 signatures a second at the default range size
  of 480. A busier network needs larger ranges.
- **Several provers.** A chain proof belongs to one prover's cut into ranges, so a node cannot extend one
  prover's ranges with another's chain proof.
- **How a network moves from one proof format to the next.**
- **Wire caps on proof messages.** A reply holds at most `MAX_INTERVAL_ENTRIES` entries and one proof of at
  most `MAX_AUTHORIZATION_PROOF_BYTES` (2 MiB). The caps on its ranges and their transactions (8.5) are
  provisional, and they bind the prover: an interval is one reply, so no range may pass the cap on
  transactions. A replier whose ranges do not fit one reply sends the first of them without the proof (8.5).
  The cap on the digests of a reply is provisional too: a node whose proven chain ends more than
  `MAX_RANGE_DIGESTS_PER_REPLY` ranges before the end of a peer's chain proof gets nothing from that peer, and
  every peer's chain proof ends at about the same height: once the chain holds that many ranges a new node
  cannot sync from proofs. That is about 500 million signatures of full ranges, and 34 MB in one message;
  digests in pages would lift it, at 32 bytes of the asker's memory a range.
- **Requests for ranges and digests are not limited per peer.** Each costs the replier the reads of one
  reply: for digests, up to `MAX_RANGE_DIGESTS_PER_REPLY` range rows.
- **What a range's row holds.** A stored range is 120 bytes, about 0.25 bytes per signature at 480
  signatures a range, against the few bytes per signature the design aims at: the height and the numbers of
  transactions and entries can be derived, and a node that serves needs the range ends and the digests alone.
- **Folding from genesis.** After a reorg that took the chain proof (8.6), a node folds the output at its
  proven end from every range's digest, one read a range: at a start, at each block the reorg
  disconnects, and for each listing or digests until it holds a chain proof again. The prover, in
  the same place with no proof in its window, proves the chain again from genesis. Finality shallower than
  `RANGE_DEPTH` rules both out.
- **The proof ahead is kept in memory, for one peer's ranges.** A node that restarts, or whose peer leaves,
  while it takes ranges under a proof ahead asks for the digests again, from where its proven chain then ends.
  Keeping the proof ahead on disk, or taking the ranges under it from any peer, would avoid that. A range of
  that peer that is not its digest's is held to be its fault; a peer whose own proven chain was cut back and
  proven again in other ranges, between two replies or while its proof ahead was stalled, sends such a range
  honestly. On a prover's node, a proof ahead that goes or stalls before the proven chain reaches its end has
  the prover take the proven chain back to the end of the chain proof it started from (8.6), which ends that
  proof ahead, and the ranges taken under one have it drop those it was proving: a peer that gives digests
  whose proof verifies, then some of the ranges and no more, again and again, holds that prover back for as
  long as it stays connected.
- **Digests on the event loop.** Folding a reply of digests is one hash a digest, up to about a million, and
  a node holds them in memory, 32 bytes each, until it has taken their ranges.
- **The prover's chain proofs across a restart.** The prover keeps its window of chain proofs (8.6) in memory.
  A reorg below the proven chain's end soon after a restart, or a restart soon after such a reorg, therefore
  costs every range from genesis, not the reverted ones alone. Finality shallower than `RANGE_DEPTH` rules it
  out; keeping the window on disk would too.
- **A false worker that fails every job.** The pool gives a job to the first worker that is free, and a worker
  that answers at once that it cannot prove is free again at once: it can take each job before an honest
  worker asks for one. The prover gives a failed range to the workers again (8.9), so this costs time and no
  proof, which is what the design allows a false worker; bounding the time needs the pool to hold a worker's
  failures against it, or workers that are authenticated.
- **Proven marks.** The mark holds the hash of the block a range starts after
  (5.1). The node uses the mark to distinguish a proven entry from a signed
  one even after the range is dropped (8.7). Whether to keep the hash in
  the mark is open.
- **A range of more blocks than an interval.** A block without a covered transaction adds no entry, and a
  range closes only once it holds one, so on an idle network a single range can span more than
  `MAX_INTERVAL_BLOCKS` blocks. A node holds an interval's headers in memory until the proof verifies, so one
  that does not hold those blocks syncs them by signatures, and its proven chain follows once it holds them
  (8.5). It needs a peer that kept the signatures of the few covered transactions in that range (8.7).
- **A node whose proven chain ends below its head** cannot sync from proofs: an interval starts where the
  proven chain ends, and the node already holds the blocks after it. It syncs by signatures and extends its
  proven chain over the blocks it holds (8.5). So a node that fell back to signatures once stays on them until
  its proven chain has caught up with its head.
- **Peers that kept signatures.** Nothing tells a node which of its peers replaced their signatures (8.7). A
  node that syncs by signatures learns it from `NotFound` and can sync the
  proven blocks only from a peer that kept them. A network where nodes replace them needs nodes that keep
  them, as the prover's does, and a way to find those.
- **One peer for a whole interval.** The listing, headers, transaction lists and transactions all come from
  the peer that sent the listing. Fetching the bodies from several peers would be faster and would need the
  failure to stay attributable to the peer that sent the listing.
