# The SN-Bridge: design (draft)

The design of the SN-Bridge, the STRK bridge between SNL2 and SNL1, in seven parts (D1 to D7), with its
terms before them and the questions it answers or leaves open (Q-a to Q-p) after them. It is a draft:
nothing in it is implemented, and a section is agreed only when the team and the requirements' owner have
reviewed it. What it says of SNL1 is the protocol as on `main` (`WORKING_DESIGN.md`,
`ACCOUNT_TX_DESIGN.md` and `../DEVNET.md`, read at `b8970ff2`). An account's rules are its policy, as
`main` names them since 17 December.

Two parties act on the bridge's contracts. The **signers** sign the bridge's transfers and attest what
they read on the other chain, and set nothing. The bridge's **governance** sets the SNBL2's config and makes
its other administrative calls, through roles held by governance accounts, which D2 names.

## Terms

| Term | Meaning |
|---|---|
| SNL1 | Starknet L1, this repository's network |
| SNL2 | Starknet-L2, the network called Starknet today |
| SN-Bridge | The STRK bridge between SNL1 and SNL2 |
| SNBL1 | The SN-Bridge's head on SNL1: one account, which the signers control. Releases are paid from its balance and locks are paid into it |
| SNBL2 | The SN-Bridge's head on SNL2: its contracts, the bridge and the registry |
| A burn | The SNL2 request that starts a transfer to SNL1 |
| `burn_seq` | A burn's number in the order the SNBL2 took the burns. It is no SNBL1 nonce: a manual transaction of the SNBL1 has none (D3, item 3) |
| SNL1 nonce | The `nonce` field of an SNL1 transaction, the protocol's term: its account's count of the transactions it has sent |
| SNBL1 nonce | An SNL1 nonce of the SNBL1, and the only kind the bridge names. The SNBL2 gives these out (D3, item 3) |
| A lock | The SNL1 transfer to the SNBL1 that starts a transfer to SNL2 |
| A release | The SNL1 transaction by which the SNBL1 pays a burn |
| A NOP | A transaction of the SNBL1 that only uses up an SNBL1 nonce: a transfer with no recipient. The signers sign one for a manual SNBL1 nonce that governance gives up (D3, item 8) |
| The treasury | An SNL1 account outside the SN-Bridge, with signers of its own, that holds most of the supply. It tops the SNBL1 up by hand, and before its first top-up the SNBL1 pays nothing |
| The mint manager | A contract on SNL2 that holds a mint right on STRK and limits what the SNBL2 may mint. Its design is apart, and D2, item 7 says what the bridge needs of it |
| F | The fee of a transfer to SNL1. The SNBL2 fixes it at the burn and takes it off the amount. It is an estimate of the release's SNL1 fee, not that fee itself |

---

## D1. Both flows, state by state

Status: proposed. It follows D2, D3 and D4. New here: the signers act on final state alone (item 4), four
calls of governance (items 6 and 7), and the cases of an SNBL1 nonce that carries no release (item 8). A
state is what the two chains show: a signer follows each burn and each lock by it, and reads it again after
a restart.

1. **A burn, from SNL2 to SNL1.**

   | State | Seen in | Moves on when | If it does not |
   |---|---|---|---|
   | Taken | The SNBL2: the burn, with its release's SNBL1 nonce and gas price | The burn's block is final on SNL2 (Q-j) | A reorg removes the burn with its burning of the STRK. Nothing was signed |
   | Final | SNL2 | The SNBL1's balance, read as item 4 says, covers it and the releases ahead of it | It waits for a top-up, and so do the burns behind it |
   | Being signed | The registry: fewer than k signatures of its release | The k-th is posted | Fewer than k signers work: it waits, and an alert tells (item 5) |
   | Signed | The registry | Its SNBL1 nonce is next and a block includes it | A valid bid can still wait during congestion. Resubmit unchanged if dropped. Later releases wait for its nonce (D3, item 4) |
   | Waiting on SNL1 | Its status: `delayed`, no outcome yet. Only if the row it names has a delay or a watcher's alert holds it (Q-b) | A block's `releases` list shows it as `released` | An alert reschedules it: it still waits. `dropped`, for funds or as canceled: the last row |
   | Paid | Its block, or a `releases` entry `released` | That block is final: the end | A reorg puts it back in the pool, and it is submitted again (item 4) |
   | Not paid, SNBL1 nonce used | A `releases` entry `dropped`, or another transaction with its SNBL1 nonce (D3, item 6) | Nothing: a burn gets no second SNBL1 nonce (D3, item 7) | It stays unpaid, and an alert tells (Open). The burns behind it are not held back |

   On `main` a transfer that waits is included when the balance covers its fee alone and the fee fits the
   account's delayed fee cap. Its amount is checked at the release. So with a delay, SNL1 does not refuse a
   release the SNBL1 cannot pay: it drops it later, and holding it back is the signers' own check. A cap
   below the fees of the releases that wait at once holds back the next one.

2. **A lock, from SNL1 to SNL2.**

   | State | Seen in | Moves on when | If it does not |
   |---|---|---|---|
   | Included | SNL1: a transaction that pays the SNBL1 | It is credited: in its block, or by a `releases` entry `released` (D4, item 1) | Dropped while it waits: it never was a lock |
   | Credited | SNL1 | Its crediting block is final (Q-j) | A reorg: it is read again where it lands |
   | Final | SNL1 | Each signer judges it by the rules of its height (D4, items 2 to 4) and attests a lock | Not a lock: the end. Its STRK stays in the SNBL1 (D4, item 6) |
   | Being attested | The SNBL2: fewer than k equal attestations | The k-th equal one makes its mint owed | Their attestations differ (item 6), or fewer than k work (item 5) |
   | Owed | The SNBL2 | The mint manager allows it and no older mint is owed | It waits, in order. The mint manager refuses it: Refused |
   | Refused | The SNBL2: still owed, and its refusal recorded and emitted (D2, item 7) | `mint_owed` tries it again and the mint manager allows it | Refused again, or parked or blocked by governance (item 7) |
   | Minted | The SNBL2 | The end | |

3. **A pause stops the calls and loses nothing.** It stops the calls of users and signers (D2, items 3 and
   6). A burn taken before it keeps its state, and a release with k posted signatures can still be
   submitted. SNL1 cannot be paused, so locks keep arriving: they are attested after the pause, since an
   attestation has no deadline.

4. **The signers act on final state alone.** A signer signs from final SNL2 data, the burn,
   since it fixes an SNBL1 nonce. It attests from final SNL1 data. It reads posted signatures at
   once. So a reorg short of finality changes nothing a signer did: a release that
   it takes out of a block returns to the pools, which do not announce it again, and the submitter sends it
   until its block is final. What makes a block final on SNL1 is the protocol's to give (Q-j), and this
   design rests on it.

   The SNBL1's balance is read the same way: a credit counts once final, a debit at once. On `main`
   `spq_getAccount` reads only the head, which `at` pins, so a signer reads the head's balance and subtracts
   every credit to the SNBL1 above the final height: each transfer credited there, in its own block or by a
   `releases` entry `released` (D4, item 1). For each block paying the SNBL1, also subtract an upper
   bound on its reward, the block reward at its height (`WORKING_DESIGN.md`, 6.4) plus `gas_used` times the highest signed `price` in that block (zero for
   an empty block). Include alerts, whose bids have no ceiling. What remains is at most the final
   balance less subsequent debits. The releases ahead of one are those not yet
   paid out: not included yet, or waiting for their release. A read of an account at a block would make this
   one call, which the protocol does not have yet.

5. **A signer that restarts reads both chains and sends only what is missing.** The SNBL2's views give every
   burn, signature and attestation (D2, item 3), and SNL1 gives every transaction of the SNBL1.
   From which SNL1 height it reads the transfers to the SNBL1 again is Q-g's, still open. Fewer than k
   working signers stop both flows with no failed call, so the alert is on age: a final burn without k
   signatures, or a final lock without k equal attestations, after a set time. The time does not run during
   a pause, nor for a burn that waits for a top-up, which has an alert of its own.

6. **Attestations of one lock that differ. Proposed: one call of governance.** An attestation names what the
   signer read, `(a, amount)`, and a lock becomes owed at the k-th equal one (D2, item 3). Honest signers
   read one final block under one version of the rules, so two attestations that differ are a fault: of a
   signer, or of the node it reads (D6). Up to n − k can differ and the lock still mints. Past that it is
   neither owed nor minted, and it stays so, since a signer attests a lock once: an alert tells. Governance
   then clears the lock's attestations, `clear_lock_attestations(tx_hash)`, refused once the lock is owed,
   minted or blocked (item 7), and every signer attests it again. The call suppresses no lock (Open) and
   undoes nothing: a lock has no SNBL1 nonce, and no mint is owed before the k-th equal attestation. For the
   team.

7. **An owed mint that the mint manager refuses. Proposed: it is retried, and governance can park and block
   it.** The mint manager refuses a mint that is too big for its policy. If it is the policy's budget that
   is too small, the mint stays owed, the SNBL2 records the refusal and emits it (D2, item 7), an alert
   tells, and `mint_owed` tries it again: time, or the mint manager's admin, makes room. Meanwhile it holds
   back the mints behind it, so governance can park it, `park_mint(tx_hash)`, which takes it out of the
   order, and `unpark_mint(tx_hash)` puts it back as the newest owed. If the mint itself is wrong, attested
   by an attack or an error, governance blocks it once it is parked, `block_mint(tx_hash)`, for good. The
   SNBL2 records the lock as blocked: no call unparks, mints or attests it, or clears its attestations, and
   a signer that restarts reads it as blocked, not as a lock still to attest (item 5). What becomes of that
   lock's STRK on SNL1, if there is any, is a recovery by hand, not designed here. For the team.

8. **An SNBL1 nonce that carries no release.** What happens follows from what the SNBL2's record says of it
   (D3, items 3 and 6).

   | Case | What happens | Who acts |
   |---|---|---|
   | A manual transaction is planned: a policy change, a transfer of funds | `take_manual_snbl1_nonce` gives it the counter's next SNBL1 nonce before it is signed, and the counter skips that one. The releases behind it wait for it | Governance, then the SNBL1's key holders by hand |
   | A manual SNBL1 nonce gets no transaction | It holds back every release behind it. Governance gives it up, and the signers sign a NOP that uses it up (D3, item 8) | Governance, then the signers |
   | A transaction is sent out of band, with an SNBL1 nonce the counter has not given | The counter must skip it: the same call, after the fact. It names the SNBL1 nonce, and is refused if a burn took it meanwhile (D3, item 3) | Governance |
   | A transaction is sent out of band, with a burn's SNBL1 nonce | The burn's release cannot be included, and the burn stays unpaid (D3, item 7; Open) | The signers report it |

### Open

- **Finality on SNL1 (Q-j).** The design deals with final state only, and `main` has no finality rule yet.
  What the design must add, if anything, follows from how SNL1 realizes finality.
- **The calls of items 6 and 7.** D2 does not have them: they enter D2's item 4 once the team agrees to
  them, with the lock record's blocked state (D2, item 2) and the refusals of `attest_lock` and `mint_owed`
  that follow from it (D2, item 3), and settle D2's Open points on signers that disagree and on a mint
  refused for good.
- **Suppressing a lock before it is owed. To consider.** Governance could suppress a lock by its hash before
  it is attested, or even before it is final, for example on a suspected regulatory impediment, and let it
  go on once it can be served. Whether the bridge needs it, and what becomes of a lock that stays
  suppressed, are not decided.
- **A burn that stays unpaid.** A burn gets no second SNBL1 nonce (D3, item 7), so one whose release is
  dropped, or whose SNBL1 nonce a transaction signed outside the counter uses, is not paid. A policy
  change of the SNBL1 that sets `stop_actions` cancels every release that waits (`ACCOUNT_TX_DESIGN.md`,
  3.5), so each one leaves such burns. How they are paid is open.
- **Locks that wait, a partly attested lock against a changed k.** As D2 and D4 leave them.

---

## D2. The SNBL2's interfaces

Status: proposed. The calls follow D3 and D4. New here: one holder of the signers
(item 1), one attestation per signer and lock (item 3), the role each call needs (item 5), what a pause
stops (item 6), and that a burn's recipient may not be the SNBL1. Names are placeholders.

The SNBL2 is two contracts. The **bridge** takes burns, counts attestations and mints. The
**registry** holds the signers and collects their signatures of releases. No third contract stands beside
them (Q-d).

1. **The registry holds the signers, and the bridge asks it.** A signer is an SNL2 account with its SNL1 key
   and that key's scheme. The bridge keeps no list of its own: it reads the registry's
   list, so the two cannot differ. The registry asks the bridge in turn whether a burn, or a given-up SNBL1
   nonce for a NOP, exists (item 3), so each holds the other's address.

2. **What the two contracts record.** An SNL1 address and a transaction hash are 32 bytes, more than a felt
   holds, so both are `u256`. One unit of STRK on SNL2 is one base unit on SNL1: 10^18 to a STRK on both.

   | Record | Key | Holds |
   |---|---|---|
   | A burn | Its `burn_seq`, a number the bridge gives in the order of the burns | The caller, the SNL1 recipient, the amount, F, and its release's `snbl1_nonce`, `price` (D3, item 4) |
   | A lock | The SNL1 transaction's hash | Each signer's attestation of `(a, amount)`, whether its mint is owed or made, whether an owed mint's last try was refused, and its place in the order in which mints became owed |
   | An SNBL1 nonce | Its number | The burn it was given to, or that it is a manual one. A manual one also holds whether it is given up, and then its NOP's `price` (D3, items 3 and 8) |
   | The lock rules | A version number | `(start height, min_lock, whitelist)` (D4, item 4) |
   | A signer, in the registry | The SNL2 account | Its SNL1 key and the key's scheme, and whether it was removed or revoked |
   | A signature, in the registry | Its kind, a release or a NOP; the burn's `burn_seq` or the NOP's SNBL1 nonce; the signer | The signature's hash, and the hash of the SNL2 transaction that posted it |
   | The counters | | The next `burn_seq` and the next SNBL1 nonce |
   | The config | | SNL1's chain ID, the SNBL1's address and the triplet index of its releases (D3, item 2), `price`, F, `min_burn`, k, the registry, and the address it mints and burns through. The registry's config is the bridge's address. Each scheme's signature length is a constant of the registry's code, not a record |

3. **The calls of users and signers.** Views on both contracts give every record above by its key, so a
   restarted signer sends only what is missing.

   | Call | By | Refused unless | Does, and emits |
   |---|---|---|---|
   | `request_burn(amount, recipient)` | A user | Not paused. The caller is whitelisted, if a whitelist applies (Q-a). `min_burn ≤ amount`, `F < amount`, and `amount` fits 128 bits (D3, item 5). The recipient is not the SNBL1. The caller's allowance covers `amount` | Takes the STRK by allowance and burns it (item 7). Records the burn, with the counter's next SNBL1 nonce and the config's gas price. `BurnTaken` |
   | `attest_lock(tx_hash, a, amount)` | A signer | Not paused. The caller is a signer and has not attested this `tx_hash`. `a` is a non-zero SNL2 address. `amount` is positive and fits 128 bits | Records it: `LockAttested`. At the k-th attestation equal in `(a, amount)`, a lock neither owed nor minted becomes owed. The bridge tries its mint at once only if no older mint is owed. Otherwise it waits its turn for `mint_owed`. A refusal is recorded, not reverted (item 7). `Minted` or `MintRefused` for that try |
   | `mint_owed(max)` | Anyone | Not paused. A mint is owed | Makes owed mints, oldest first and at most `max` of them, and stops at the first the mint manager refuses, which it records as refused. `Minted`, `MintRefused` |
   | `post_signature(burn_seq, signature)`, on the registry | A signer | Not paused. The caller is a signer and has not posted for this burn. The burn exists, which the registry asks the bridge. The signature has the length of the key's scheme | Stores the signature's hash and the hash of the transaction that posts it. `SignaturePosted` names the burn and the transactions that posted for it so far, each with its signer |
   | `post_nop_signature(snbl1_nonce, signature)`, on the registry | A signer | As `post_signature`, with a given-up SNBL1 nonce in place of a burn | The same, under the NOP's kind and its SNBL1 nonce. `NopSignaturePosted` |

   A signature travels in the calldata of the transaction that posts it and in no event, whatever its
   scheme: one path serves them all, and the longest signature sets it. A 128f signature is 17,088 bytes,
   554 felts as a `ByteArray`: more than the 300 an event holds, and well within the 5,000 of a
   transaction's calldata. Each post's event names all the posting transactions of its burn or NOP so far.
   Whoever assembles a release reads those
   transactions from an SNL2 node, takes each signature from the calldata, and checks it against the stored
   hash and the signer's key. The registry does not verify a signature.

4. **Governance's calls.** Each emits one event, named in its row. A call that sets a value emits the
   old one and the new one.

   | Call | Refused unless | Does |
   |---|---|---|
   | `init(config, first_snbl1_nonce)` | Not initialized yet. A value that has a setter passes that setter's check: `init` and the setter run the same code | Sets the config and the counter's first SNBL1 nonce: the SNBL1's next SNL1 nonce at that time (D5). `Initialized` |
   | `set_price(price)`, `set_fee(F)`, `set_min_burn` | `price` is positive and fits 128 bits. F fits 128 bits | Applies to future burns and manual nonces given up from then on. Governance keeps `price` within SNL1's transfer bounds (D3, item 5) and low enough for the SNBL1's delayed fee cap (D5). `PriceSet`, `FeeSet`, `MinBurnSet` |
   | `set_quorum(k)` | `k ≥ 1` | Sets k, for the attestations counted from then on (a lock partly attested is under Open). `QuorumSet` |
   | `set_lock_rules(start_height, min_lock, whitelist)` | `start_height` is above the last version's | Appends a version (D4, item 4). The bridge cannot see SNL1's height, so keeping the start ahead is governance's care (D4, item 4). `LockRulesSet` |
   | `take_manual_snbl1_nonce(snbl1_nonce)` | `snbl1_nonce` is the counter's next | Gives it to no burn and records it as manual: for a manual transaction not signed yet, or for one already included outside the counter (D3, item 3). `ManualSnbl1NonceTaken` |
   | `give_up_manual_snbl1_nonce(snbl1_nonce)` | The record marks the SNBL1 nonce as manual and not given up | Records it as given up, with the config's gas price for its NOP. The signers sign the NOP, which uses the SNBL1 nonce up, unless SNL1 shows it as used already (D3, item 8). `ManualSnbl1NonceGivenUp` |
   | `register_signer(account, key, scheme)`, on the registry | A non-zero account and key. The key is not revoked. The scheme is one of SNL1's, whose signature lengths the registry holds | Adds the signer. `SignerRegistered` |
   | `remove_signer(account)`, `revoke_signer(account)`, on the registry | The account is a signer | Takes the signer off the list, so it attests and posts no more. The bridge still counts a removed signer's earlier attestations, and not a revoked signer's, whose key is refused from then on. Neither touches a posted signature: SNL1 accepts it while its key is in the SNBL1's policy, and taking the key out is a policy change of the SNBL1 (D5, item 6). `SignerRemoved`, `SignerRevoked` |

5. **Roles.** The contracts take their roles from an existing role library. The app governor makes every call
   of item 4. The security agent pauses the bridge and the security governor unpauses it, as the library's
   pause component has it (item 6). Upgrades go through the library's upgrade component, with its delay and
   its upgrade roles. Signers are not a role: they are the registry's list, which the app governor writes.

6. **One pause, on the bridge, stops the calls of item 3 and nothing else.** The registry asks the bridge
   whether it is paused, as it asks whether a burn exists, so its two calls stop with the bridge's and no
   second pause can differ from the first. Governance's calls and the views work while paused, so a paused
   bridge can be repaired. SNL1 has no pause: a release whose k signatures are already posted can still be
   submitted. Limits on what is minted are the mint manager's (item 7).

7. **What the bridge calls to mint and burn.** One address from its config: the mint
   manager, and until it exists a stand-in token. Of the mint manager the bridge needs two calls, and to be
   one of its eligible minters. `mint_request(beneficiary, amount)` mints to the beneficiary, here the
   lock's `a`, against the calling minter's quota, allowance or other policy. `burn_request(amount)` burns
   from the caller's own balance, for an eligible minter only, as USDC's burn does. A refusal is contained:
   the bridge calls `mint_request` through a safe dispatcher, so a refusal comes back to it, as an error or
   a returned status, and does not revert the attestation or the `mint_owed` that tried the mint. The bridge
   then keeps the mint owed, records it as refused, and emits `MintRefused`, with the lock's hash and the
   reason. Any error counts as a refusal: an error that is none, such as a caller's gas running short, costs
   a retry. The stand-in token takes `permissioned_mint` to the lock's `a` and `permissioned_burn` of the
   bridge's own balance, and refuses no mint.

### Open

- **An owed mint that is refused for good.** Mints keep their order, so it holds back every mint behind
  it. Setting it aside would be governance's to do. With which call, and what becomes of its lock's STRK,
  is not designed. D1 takes it.
- **How a whitelist is held (Q-a).** For `request_burn` and in a version of the lock rules: a list or a
  commitment. It waits for Q-a.
- **The upper bound of `a` (D4, Open).** If `a` is a Cairo `ContractAddress`, the bound is `2^251 − 256`,
  not `2^251`. That is read from a 2024 checkout of the compiler, and needs confirming for the version the
  contracts build with. D4 would then say so.
- **A changed k against locks partly attested.** The count is taken at an attestation. A lock that
  already has a new, lower k of equal attestations gets no further one to make it owed. A call that
  recounts one lock would do. Not designed.
- **Signers that disagree on a lock.** Fewer than k equal attestations leave it neither owed nor minted.
  D1 says what follows.
- **What D4 leaves open reaches these calls.** `attest_lock` gains a version if attestations name the
  rules they were judged under. No call records how far the scan has gone (Q-g). Whether a lock mints its
  full amount waits for Q-i.

---

## D3. The release, field by field

Status: proposed, but for what answers Q-c, Q-d, Q-e and Q-p, which the team decided on 17 and 20
December: items 4 and 7, and of items 1 and 3 that the SNBL2 fixes a release's fields and gives every SNBL1
nonce after the setup's, which is 0 (D5, item 4). The metadata's value, what breaks the counter's rule, and
items 5, 6 and 8 are new.

1. **A release's bytes follow from SNBL2 data alone.** For each burn the SNBL2 records its `burn_seq`, its
   SNL1 recipient, its amount, its F, and its release's SNBL1 nonce and gas price (item 4). A signer builds
   the body from that record and the SNBL2's config, and reads nothing else for it: no SNL1 state and no
   clock. A body has one encoding, so two signers that read one config get the same bytes and the same hash
   to sign. SNL1 state decides only when a signer signs (D1, item 1), never what.

2. **The fields.**

   | Field | Value | Fixed by |
   |---|---|---|
   | `version` | 1 | The protocol |
   | Flags | 0 | The protocol |
   | `sender` | The SNBL1's address | The SNBL2's config |
   | `nonce` | The burn's `snbl1_nonce` | The SNBL2's counter (item 3) |
   | `price` | The burn's | The SNBL2's config, when it takes the burn (item 4) |
   | `action` | `transfer` | The protocol |
   | `triplet_index` | The row of the SNBL1's policy that its releases go through (D5) | The SNBL2's config |
   | `token_id` | 0 (STRK) | The protocol |
   | `transfers` | One: the burn's recipient, its amount minus F | The burn |
   | `metadata` | The burn's `burn_seq`, as 32 bytes, big-endian | The burn |

   SNL1's chain ID, from the SNBL2's config, is no field of the body: it goes into the hash that the
   signers sign. The row fixes whether the SNBL1's guardian signs too, how many owner keys sign, and the
   delay of the release (Q-b).

   The metadata lets anyone follow the releases on SNL1 alone. A release pays in its block or, if it waits,
   in the block whose `releases` list shows it as `released`. So two releases with one `burn_seq` that both
   paid are a burn paid twice, and one whose `burn_seq` the SNBL2 does not hold pays no burn. A NOP carries
   its SNBL1 nonce with the top bit set (item 8), so it reads as no release. The 32 bytes add to the body,
   so to the fee that F estimates. A release never reads as a lock: no transaction the SNBL1 sends is one
   (D4, item 1).

3. **After its setup, every transaction of the SNBL1 takes its SNBL1 nonce from a counter on the SNBL2
   (Q-c).** The setup's policy change, at SNBL1 nonce 0, comes before the counter, which starts after it (D5,
   item 4). An SNBL1 nonce is the `nonce` field of a transaction the SNBL1 sends on SNL1. The SNBL2 holds the
   next one and
   gives one to each burn as it takes it, so the releases keep the burns' order. A manual transaction takes
   its own from the same counter, by a call of governance, before it is signed, and the SNBL2 records it as
   a manual one. No signer takes one from SNL1. Only a manual act breaks the rule, in two ways:
   - **A transaction signed outside the counter is included.** If its SNBL1 nonce was given to a burn, that
     burn's release can never be included, and the burn stays unpaid (item 7). If the counter has not given
     it yet, governance has the counter skip it, with the call that takes a manual SNBL1 nonce, which
     records it as one. The call names the SNBL1 nonce and is refused unless it is the counter's next. So
     one made after a burn took that SNBL1 nonce fails, and that burn is the first case.
   - **An SNBL1 nonce taken for a manual transaction not signed yet is never used.** An account's SNL1
     nonces have no gaps, so every release behind it waits until a transaction that carries it is included:
     the manual transaction or, once governance gives the SNBL1 nonce up, a NOP (item 8).

4. **A burn has one release at a fixed bid (Q-d, Q-e, Q-p). Decided.** The SNBL2 records the next
   SNBL1 nonce and the configured `price` when it takes a burn. The registry keys signatures by the
   burn's `burn_seq` and the signer. A release that leaves the pools is submitted again unchanged.
   If producers prefer higher bids, later releases wait for this nonce too. Changing the configured
   price only affects future burns.

5. **The SNBL2 takes only a burn whose release can be valid.** A transfer's amount must be positive, so a
   burn of F or less is refused, and so is an amount beyond 128 bits. Governance must keep `price`
   between SNL1's `min_price` and `max_price`, inclusive (D2, item 4). A bid outside this range
   can never be included on that network and would block all subsequent releases.
   F and the minimums are there to make abuse costly, not to
   earn: F is governance's estimate of a release's SNL1 fee, and `min_burn`, like `min_lock` (D4, item 3), is
   about $10's worth, set in STRK (the design review).

6. **Every transaction the SNBL1 sends is checked against the SNBL2's record.** In final blocks a signer
   reads each transaction whose sender is the SNBL1, from SNBL1 nonce 1 on, the counter's first: SNBL1
   nonce 0 is the setup's policy change (D5, item 4). One whose hash is that of a burn's release is a
   release, paid in that block or waiting to be released. One whose hash is that of a given-up SNBL1 nonce's
   NOP is that NOP (item 8). Any other whose SNBL1 nonce the record marks as manual is that manual
   transaction. Any other was signed outside the counter, and costs a burn its SNBL1 nonce: the burn it was
   given to, or the next burn if it was not given yet and the counter does not skip it first (item 3). The
   signers report it. They do not repair it.

7. **No burn gets a second SNBL1 nonce. Decided.** A renewed attempt, a release of the same burn with a new
   SNBL1 nonce, is the one way honest signers would pay a burn twice, since both releases are valid on
   SNL1. The bridge has none. A burn whose SNBL1 nonce is used without paying it, by its release dropped
   while it waits or by a transaction signed outside the counter (item 3), stays unpaid, and an alert tells
   (D1, Open).

8. **A manual SNBL1 nonce that gets no transaction is used up by a NOP.** Governance gives the SNBL1 nonce
   up with a call (D2, item 4). Only a manual one can be given up: a burn's SNBL1 nonce carries its release.
   The signers then sign a NOP as they sign a release: a transfer with no recipient, with that SNBL1 nonce
   and the gas price the call recorded. A signer signs it, and a submitter sends it, only while final SNL1 data
   shows the SNBL1 nonce as not used. So giving up one that a transaction signed outside the counter already
   used does nothing. A NOP's metadata is its SNBL1 nonce with the top bit set, as 32 bytes, which no
   release carries and no lock can (D4, item 2). Its work is done when it is included: it then waits its
   row's delay with nothing to pay, and its fee comes out of the SNBL1's balance. If the manual
   transaction was signed after all, SNL1 includes one of the two and the SNBL1 nonce is used either way:
   the bridge does not race it.

### Open

- **The release bid (Q-p).** Choose the configured price within SNL1's transfer bounds, and with it the
  SNBL1's delayed fee cap (D5), which the fees of the releases that wait at once must fit.
  A bid that meets the minimum has no guarantee of prompt inclusion.
- **The signatures (Q-b).** Item 1 needs the signed hash not to name which keys sign, so that any k
  signatures assemble. On `main` it names the row and not the keys, and a transaction carries exactly as
  many owner signatures as the row asks for, in the order of their keys. The triplet index in the SNBL2's
  config must name the row that the SNBL1's policy in force has there. D5 keeps the releases' row, which
  asks for no guardian, at index 0 in every policy (items 2 and 6).

---

## D4. Which transfers to the SNBL1 are locks

Status: proposed. Items 1 and 2 are new. Items 3 to 5 follow the answers to Q-f and Q-g, which the team
decided on 20 December, without Q-g's cursor, which is under Open. Item 6 proposes an answer to Q-h, which
the requirements own.

The rule reads SNL1 block data and the SNBL2's journal, and nothing else: what `spq_getBlock` gives with
`bodies` and `releases`. A signer judges a block only when its node gives both in full, never one in which
an entry's `body` or the `releases` list comes back `null`.

1. **A lock is a transaction, known by its hash.** A transaction with a transfer to the SNBL1 is one
   candidate, whatever else it pays. SNL1 lets a transaction pay a recipient once and never its sender, so
   it has one such transfer, and no transaction of the SNBL1 is a candidate. Its amount is that transfer's,
   its destination is its metadata, and its sender is the transaction's. It counts from the block that
   credits the SNBL1: its own block when it pays at once, or the block whose release phase lists it as
   `released`. One that waits or is rescheduled is nothing yet, and one that is dropped never is.

2. **The destination is the metadata read as one number.** On `main` a transaction's metadata is absent or
   exactly 32 bytes (`WORKING_DESIGN.md`, item 36): it has no other length. The 32 bytes, big-endian, are
   the SNL2 address `a`, valid when `1 ≤ a < 2^251`, a bound that is provisional (see Open). With no
   metadata, zero, or a number out of range, the transaction is not a lock. The signers never guess or
   repair a destination.

3. **The amount must reach the dust threshold.** A candidate whose amount is below the dust threshold,
   `min_lock`, is not a lock. If a whitelist applies (Q-a), its sender must be on it.

4. **The rules are those in force at the request (Q-f).** The SNBL2 keeps a journal of versions of
   `(min_lock, whitelist)`, each with the SNL1 height it starts at. A candidate is judged by the version in
   force at the height of the block that included it, also when it is credited later. The bridge's
   governance sets a version, with a start height still ahead.

5. **Of the transfers to the SNBL1, signers attest only the locks (Q-g).** Once a lock's crediting block is
   final (Q-j), each signer attests `(tx_hash, a, amount)` on the SNBL2; the k-th equal attestation mints,
   once per `tx_hash`. Nothing is recorded for any other transfer.

6. **What is not a lock stays in the SNBL1 (Q-h).** It adds to the balance and is never returned: the SNBL1
   pays another account only in a release, which pays a burn, or in a manual transaction of its key holders
   (D3, item 3), and otherwise pays only its transactions' fees. A top-up is one of these.

### Open

- **How far the scan has gone (Q-g). Needs further discussion.** Nothing on the SNBL2 says through which
  SNL1 height the transfers to the SNBL1 have been judged. A cursor is one possible way to gauge it: a
  height the signers report having scanned through, which a restarted signer could resume from and a new
  version of the rules could be made to start above. Whether the bridge needs one, and its rules if it
  does, are not settled.
- **The exact upper bound of `a`.** It must be what the SNBL2's address type accepts, so that no attested
  lock fails to mint because of its address. Whether that is `2^251` or slightly below is not pinned.
- **A new version against blocks already judged.** A version's start height can fall at or below a block
  a signer has judged and not yet attested. Proposed: each attestation names the version it was judged
  under, and the SNBL2 refuses a stale one. It goes with the first point.
- **Locks that wait.** A transfer waits for the delay of the row it names or for an alert of a watcher its
  account names. This draft counts such a lock when it is released. The alternative is to count only
  transfers paid at once.
- **What a signer's node keeps.** A signer reads final blocks with their transactions, and reads a lock
  that waited from the block that included it. A watcher's alert holds a lock up to two weeks after its
  request, and a lock that is due then waits for the release budget with no cap (`ACCOUNT_TX_DESIGN.md`,
  2.5), so nothing bounds how far that block is behind the one that credits the lock. A node that prunes
  answers `BLOCK_PRUNED` for the blocks it deleted, and the `--pruned` preset keeps only those of twice
  the time finality takes and those no proof covers: too few. `--keep-body-secs` sets a time and `--archive` keeps every block's transactions
  (`../DEVNET.md`). A pod's entrypoint sets retention for a producer's node only, and by a
  preset, not by `--keep-body-secs`. How deep a signer's node keeps is not
  settled. It goes with the first point and with locks that wait.
- **The fee on a lock (Q-i).** Whether the SNBL2 mints the full amount is not decided here.

---

## D5. The SNBL1's account

Status: proposed. Item 2 gives the policy for a testnet, and for mainnet as the design review of 17
December proposed it: a policy change alters it later at little cost (item 6). The other items say how the
account is set up, topped up and changed.
What they say of accounts is from `ACCOUNT_TX_DESIGN.md`.

1. **The address is the hash of a setup key, used once.** An address is H(`SNPQ/ADDRESS/v0`, scheme tag ‖
   public key), and an account with no policy yet has that key as its one owner, with no delay and no
   guardian. Governance makes a key for this alone. It signs the policy change that installs the policy
   (item 4), and that policy does not list it, so it signs for the SNBL1 no more. The address stays the
   SNBL1's whatever its keys become.

2. **The policy.**

   | | Testnet (proposed) | Mainnet (the design review's proposal) |
   |---|---|---|
   | Logical keys | One per signer, the key the registry holds for it (D2, item 1), in one slot: n = 3, SLH-BLAKE2s-128s | One per signer, n = 5, of any scheme (Q-b) |
   | Transfer row 0, the releases' | No guardian, 2 owners, 10 minutes | No guardian, k = 3 owners, about 6 to 12 hours |
   | Change row 0, the key holders' | No guardian, 2 owners, 30 minutes | No guardian, 3 owners, about 2 days |
   | Change row 1, the quick one | The guardian alone, no delay | No guardian, 4 owners, about 6 to 12 hours |
   | Guardian | A team account | None |
   | Watchers | A team account, in the security agent's place | The security agent's account |
   | Threshold as guardian, as watcher | Absent: the SNBL1 guards and watches no account | The same |
   | Delayed fee cap | Open, with the release bid (Q-p): at least the fees of the releases expected to wait at once | The same |

   The releases' row is row 0 in every policy, so the SNBL2's `triplet_index` is 0 for good. Its owner count
   is the SNBL2's k. It asks for no guardian, so only the signers sign a release, and the NOPs and the key
   holders' manual transfers go through it too. SLH-BLAKE2s-128s is the scheme the network's authorization
   proofs verify, and a 128s signature is the shorter one. The registry assumes no one scheme (Q-b).

3. **Why these rows.** k compromised keys can do what the weakest row lets them (D6, item 2). Through
   transfer row 0 what they send waits its delay. On mainnet nothing cancels it: the other n − k key holders
   are too few for either change row, so the SNBL1's balance is the bound. Change row 1 answers a fault in
   the code all signers run: four key holders request a policy change with `stop_actions` set, which cancels every release that
   waits at once (`ACCOUNT_TX_DESIGN.md`, 3.5). On a testnet the guardian's change does it. A watcher's
   alert stretches the wait of a release to its level, counted from the release's request: of those included
   while it lasts, and of those that still wait. It is the security agent's brake on SNL1, beside the pause
   on SNL2, and no pause: a release waits the level once. The least level is 2 hours, and an alert stretches
   a policy change too, though not its canceling.

4. **Setting it up, in order.** Until step 3 the setup key alone controls the account, so it holds no more
   than the fee of that step.

   1. Governance makes the setup key, and the address follows from it (item 1).
   2. The treasury pays the address the fee of one policy change.
   3. The setup key signs a policy change with SNL1 nonce 0 and the policy of item 2, through the initial
      policy's change row, which has no delay: the policy is in force from that transaction on. The setup
      key need not be kept.
   4. Once that block is final, `spq_getAccount` shows the policy in force and no pending change.
   5. The watcher has `threshold_as_watcher` set in its own account's policy, and a testnet's guardian
      `threshold_as_guardian` in its own, which the initial policy has at one: a role that is off cannot
      sign.
   6. Governance registers the n signers with the keys of the policy, and calls `init` with a config that
      holds the address and `triplet_index` 0, and with `first_snbl1_nonce` 1 (D2, item 4).
   7. The treasury tops the SNBL1 up (item 5).

5. **A top-up is a transfer from the treasury with no metadata.** It is no lock (D4, item 2), so it starts
   nothing and adds to the balance. One whose metadata held an SNL2 address would be a lock and mint on
   SNL2: the treasury leaves the field empty. A
   signer counts a top-up toward the releases that wait once the block that credits the SNBL1 is final
   (D1, item 4), which comes after its own block if the treasury's row has a delay (D4, item 1).

6. **Later changes are made by hand.** A new key, k or delay is a policy change through change row 0, which
   k key holders sign by hand with an SNBL1 nonce that governance takes from the counter (D1, item 8).
   Change row 1's, by four key holders or a testnet's guardian, takes its SNBL1 nonce the same way, or out
   of band in an emergency, which D1's item 8 also covers. A policy change that sets `stop_actions` cancels every release that
   waits, whose burns then stay unpaid (D1, Open), and while one is pending the SNBL1 sends no transfer. A
   submitter assembles as many signatures as the row in force asks for, so `set_quorum` can come before or
   after a change of k. The new policy keeps the releases' row at 0, and the registry follows it:
   governance registers a key once the change is in force, and removes one it dropped.

### Open

- **The values for mainnet (Q-b).** Item 2's are the design review's proposal, not final, and the
  requirements own Q-b. A row's delay is one of SNL1's fixed values, so about 6 to 12 hours is 6 hours or
  1 day.
- **Who holds the watcher**, and a testnet's guardian. With D6's Open point on governance and the security
  roles.
- **Two slots per key.** A logical key can hold a key of each hash family, the second for when the first
  scheme is declared unsafe; `main`'s node declares none yet. The registry holds one key per signer (D2,
  item 1), so this is not proposed.
- **A ceiling on the balance. To consider.** Locks add to the SNBL1's balance, and all of it is exposed (D6,
  item 2). The key holders could send what passes a ceiling back to the treasury by a manual transfer (D1,
  item 8).

---

## D6. The threat model

Status: proposed. Item 1 says what must hold, and item 2 what each party can do. Item 3 names the failure
classes the design was checked against.

1. **What must hold.** A burn is paid once, by a release of its amount minus F to its recipient, or left
   unpaid and told by an alert (D3, item 7), never paid twice. A mint is made once, for a final lock, to
   its `a`. The SNBL1 pays nothing else but its fees and what a manual transaction of its key holders pays
   (D3, item 3). Releases minus locks on SNL1 equal burns minus mints on SNL2, up to fees, transfers under
   way, blocked mints, burns left unpaid and those manual transactions.

2. **What each party can do.**

   | Party | Can | What bounds it |
   |---|---|---|
   | A user | Burn dust or many small burns; lock to an address it does not control | `min_burn`, F, `min_lock`. A valid `a` is minted to, right or wrong: the signers repair no destination (D4, item 2) |
   | One signer | Withhold. Attest or post a wrong value | Nothing it posts counts without k − 1 equal ones. With n > k it cannot stall a burn: no first caller binds (item 3) |
   | k signers, or one fault in the code they all run | Pay the SNBL1's whole balance to anyone. Have any amount minted to any address | On SNL1, on mainnet: against k keys, the SNBL1's balance; against a fault in the code, four key holders cancel the releases that wait. On a testnet the guardian's change cancels them in both cases (D5, item 3). On SNL2: the mint manager's policy, and governance, which can block a mint the mint manager refuses (D1, item 7) |
   | A testnet's guardian, or its keys | Put in a policy of its own through change row 1 (D5, item 2), which cancels every waiting release at once, and take the whole balance | Nothing but a watcher's alert, which stretches its change: its row has no delay (D5, item 3). So a testnet's balance, and who holds the guardian (D5, Open). Mainnet has no guardian |
   | A bug in the SNBL2 | Ask the mint manager for any mint. Record a burn that burned nothing, or with wrong fields | For mints, the mint manager. For releases, the SNBL1's balance: the signers build a release from the record alone |
   | The node a signer reads | Show it a lock or a release outcome that is not on the chain | SNL1 has no state root: a signer can check a block's proof of work, that a transaction is in it, and a release's outcome against the header's `release_commitment`, not a balance or why a release was dropped. So each signer reads a node of its own. k signers on one endpoint are one party |
   | SNL1's miners | Replace a block the signers took as final | How SNL1 realizes finality (Q-j): the design deals with final state only (D1, item 4). If it happens: a mint with no lock, or a burn paid twice |
   | Governance | Set k to 1, register signers, change F and the lock rules, hold the releases back with a manual SNBL1 nonce, clear a lock's attestations, park, unpark and block a mint (D1, items 6 and 7), upgrade | The upgrade delay, an event per call, and who holds the roles, which is open |
   | The security agent | Pause | The security governor unpauses |

   **k of the SNBL1's keys, compromised.** They can do what the rows of the SNBL1's policy allow them (Q-b).
   Each transfer row says whether the guardian signs too, how many owner keys sign, and a delay from none to
   a week. Through a row with no guardian and no delay they take the balance in one block. Through a row
   with a delay the transfer waits, and a policy change that sets `stop_actions` cancels it meanwhile. Such a change cancels
   every waiting release, and blocks new ones until it is in force. What is exposed is the SNBL1's whole
   balance, the treasury's top-ups and every lock not yet paid out again: the rows are the only bound. D5's
   mainnet rows have no guardian, and n − k key holders cannot change the policy, so for k compromised
   keys that balance is the bound (D5, item 3).

3. **The failure classes it was checked against.** Those a bridge of this build is open to: a burn not tied
   to the transaction that pays it, rules whose change alters how past transfers are judged, a first caller
   that binds, an id or an order derived off chain, one signer's stop that stops all, a place lost at a
   restart, an attestation that counts twice, and a setter without a check or an event. D1 to D5 answer
   each where it applies.

### Open

- **Who holds governance and the security roles**, and whether they are the signers' parties.
- **The mint manager's policy.** It is the first bound on k signers and on a bug of the SNBL2. Its plan is
  apart; D6 needs its limit per period to state what can be lost.
- **Q-b.** The rows of the SNBL1's policy decide what k compromised keys take at once.
- **A signer's own node.** Whether the signers also compare what they read, before they attest, is not
  designed.

---

## D7. The supply's accounting

Status: proposed, for Q-n. Item 1 gives the supply, item 2 where it is held, item 3 the check that nothing
is counted twice, and item 4 who runs it.

1. **The supply is SNL1's total.** It is the treasury's balance at genesis, G, which is Ethereum's final
   supply of STRK, plus the subsidies of SNL1's blocks above genesis. At height h this is
   G + M(h), the rewards of the blocks 1 to h, which stay below a fixed total (`WORKING_DESIGN.md`, 6.4).
   The genesis hash commits to G (6.6). The network's rules specify the schedule of the rewards. Transfers and fees move STRK between addresses and leave total supply unchanged.

2. **The treasury and the SNBL1 hold what Ethereum and SNL2 hold.** Their balances stand for the STRK on
   Ethereum, outside StarkGate's bridge, and on SNL2. A count across the three chains takes one side or the
   other: a site that adds every SNL1 balance to Ethereum's and SNL2's STRK counts that STRK twice.

3. **The check.** STRK on Ethereum outside StarkGate's bridge (its `totalSupply` less the bridge's
   `balanceOf`), plus STRK on SNL2 (its `total_supply` there), is set against the treasury's and the SNBL1's
   balances (`spq_getAccount`, both at one head, which `at` pins). The two sides move together when a lock is
   minted, and when a release pays a burn to an account outside the two, but for the SN-Bridge's fees.
   Everything else that changes either side is in the difference: transfers under way on either bridge; a
   burn left unpaid (D3, item 7); a release to one of the two; transfers and rewards to them that are no
   minted lock (D4, item 6; D1, item 7); what they pay to other accounts beyond releases, in a manual
   transaction of the SNBL1 (D3, item 3) too; their gas; and those fees, the F of each burn paid and any fee
   on a lock (Q-i). D6, item 1's invariant splits the SN-Bridge's part by burn and lock.

4. **Who checks.** The bridge's dashboard shows the supply and the check. Nothing in the method is private:
   SNL1 alone gives the supply, and the check reads Ethereum's and SNL2's contracts besides. What STRK's
   owners publish as its total and circulating supply, and who audits it for them, is theirs (Open).

### Open

- **Who publishes the supply and audits it (Q-n).** The requirements' owners and STRK's. The method serves
  any of them.
- **The treasury at genesis.** The design assumes it is funded at genesis, and `WORKING_DESIGN.md`, 6.6,
  starts a real network with no balances. It is the network's to settle.
- **Ethereum's final supply.** G assumes Ethereum's minting has stopped. If it keeps running, what Ethereum
  mints after SNL1's genesis is missing from G, and shows as a difference in item 3.

---

## Q. The questions

What the design answers or leaves open, and whose call each is. An answer marked **(proposed)** is the
design's suggestion, and nobody has agreed to it yet.

| # | Question | Answer | Whose call |
|---|---|---|---|
| Q-a | Who may use the SN-Bridge: anyone, or whitelisted parties alone? | Not decided. It decides whether screening and the whitelists are in scope, and whom a page for bridging is for | The requirements |
| Q-b | k and n; the signature scheme of the SNBL1's keys, and whether they may be of different schemes; its policy rows: a guardian or none, and the delay; its watchers | 128s keys of one scheme at first. The signer's config and the registry name each key's scheme and assume no one signature length, so a mix later needs no redesign (decided, 20 December). The rest open. An account holds up to 12 keys. Each transfer row of the policy fixes whether the guardian signs, how many owner keys sign and a delay from none to a week, and a release names one row (`ACCOUNT_TX_DESIGN.md`). For mainnet the design review proposed 3 of 5 keys, no guardian and a release delay of about 6 to 12 hours (D5) | The requirements; the team for the schemes |
| Q-c | What fixes the amount and the SNBL1 nonce of a release, so that all signers sign the same bytes | The SNBL2 fixes them when it takes the burn: the burn's `burn_seq`, its F and its release's SNBL1 nonce. No signer takes an SNBL1 nonce from SNL1 (D3, item 3). Decided, 17 and 20 December | The team |
| Q-d | How a burn is bound to the one release that pays it | Decided: in the SNBL2 itself, one release for one burn, with no contract beside the bridge and the registry. How: the release's fields are the burn's, and the registry keys signatures by the burn's `burn_seq` and the signer (D3, item 4) | The team |
| Q-e | When a new attempt may be signed for a burn | Never, for now: decided on 17 and 20 December. A burn has one release, with the SNBL1 nonce and gas price it got at the burn. A release that leaves the pools is sent again unchanged. A burn whose SNBL1 nonce is used without paying it stays unpaid, which is open (D1, Open) | The team |
| Q-f | Which rules judge a transfer to the SNBL1, when the dust threshold and whitelist can change | The config is journaled on SNL2 by SNL1 height, each version in force from a height still ahead. A transfer is judged by the version at its request (decided, 20 December) | The team |
| Q-g | How "ignored" is recorded, and how far SNL1 has been scanned | No mark per ignored transfer (decided, 20 December). How far the scan has gone is open and needs further discussion. A cursor that k signers attest, "SNL1 scanned through height N", is one possible way to gauge it (D4, Open) | The team |
| Q-h | Is an ignored transfer kept or returned? | Open. D4, item 6 proposes that it is kept: dust cannot pay for its return | The requirements |
| Q-i | The fees: what a user pays in each direction, and how the signers' SNL2 costs are covered | Open | The requirements |
| Q-j | What finality means on each chain | SNL1: a depth, as a parameter. SNL2: accepted on Ethereum | The requirements |
| Q-k | Is the signer in TypeScript? | Yes: a TypeScript process that signs through `starknet-pq-ledger-core` in WebAssembly (decided, 20 December). The alternative, which the team may still argue for, is a signer in Rust on `starknet-pq-ledger-core` itself, which would drop the WebAssembly layer | The team |
| Q-l | Does the bridge's code merge into `main`, which is published? | Open | The team |
| Q-m | What the first testnet needs of the bridge | Both directions on a stand-in token, with signers the team runs, a pause, and the outcomes of releases followed. Left out on purpose: external signers, an audit, hardware-held keys, screening, and the real STRK on SNL2 (decided, 20 December) | The team, with the project |
| Q-n | How the supply is counted and audited, once the bridge burns and mints on SNL2 | D7 **(proposed)**: SNL1's own total, and a check that the treasury and the SNBL1 hold what Ethereum and SNL2 hold. Who publishes and audits it is open | The requirements; the owners of STRK |
| Q-o | Which token the bridge mints on a testnet, before it can mint STRK there | A stand-in token the team deploys, with the bridge as its minter (decided, 20 December) | The team, with the project |
| Q-p | How much should a release bid per gas? | The SNBL2 copies its configured `price` onto each burn. Later changes leave existing bids unchanged. Choose a rate within SNL1's transfer bounds, allowing for congestion and the effect on later releases (D3, Open) | The team, with the protocol's owners |
