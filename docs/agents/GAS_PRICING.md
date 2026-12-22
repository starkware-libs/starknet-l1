# Gas pricing (draft)

**A standard payment costs 155,196 gas.** Three SLH-BLAKE2s-128s keys sign an
immediate transfer to two existing accounts. The sender has one watchtower
with no active alert. The payment has no guardian signatures or metadata.

The network is sized for 100 standard payments per second. At that rate, a
20-second block uses 2,000 slots (49%) and 310,392,000 inclusion gas (69%).

| Per block | Default on every network |
|---|---:|
| Inclusion gas | 450,000,000 |
| Release gas, independent of inclusion | 450,000,000 |
| Transaction slots | 4,096 |

## What the sender pays

**Fee = signed price × inclusion gas.** The sender signs the rate. The total
can change before inclusion because gas depends on the state after releases
and earlier transactions in the block. The producer receives the full fee.

| Default price bound | STRK per gas | Fee for a standard payment |
|---|---:|---:|
| Minimum | 0.0000001 | 0.0155196 STRK |
| Maximum | 0.0013 | 201.7548 STRK |

Both bounds are inclusive. The minimum applies to every action and is the
wallet and simulator default. The maximum applies to all transfers and policy
changes. Alerts have no price ceiling.

## Inclusion gas

Add the common charges, one total per signer and the applicable action charges.

| Common charge | Gas |
|---|---:|
| Encoded body including metadata, plus two one-byte signer counts | 16 × (body bytes + 2) |
| Sender balance and nonce, including the read | 1,000 |
| Sender policy, even if implicit | 500 |
| Guardian policy, once if any guardian key signs | 500 |
| Each distinct watchtower needed for delay or policy resolution | 4,000 |

Count each watchtower once across both roles, even if idle. Transfers and
policy changes check the sender's watchtowers for delays. Any action can
require [history reads](ACCOUNT_TX_DESIGN.md#watcher-history) to resolve pending
policies. Count the guardian’s history only when a guardian key signs.
Caching, prefetching and log length never change the charge.

Owner and guardian keys cost the same per signature. Each validated key's
scheme determines the verification cost and fixed signature size.
The transaction hash covers the network ID and the body. The block commits
to the ordered signing keys.

| Scheme | Verification | Signature at 1 gas/byte | 33-byte key at 16 gas/byte | Total |
|---|---:|---:|---:|---:|
| SLH-BLAKE2s-128s | 40,000 | 7,856 | 528 | 48,384 |
| SLH-DSA-SHA2-128s | 50,000 | 7,856 | 528 | 58,384 |
| SLH-BLAKE2s-128f | 110,000 | 17,088 | 528 | 127,616 |
| SLH-DSA-SHA2-128f | 135,000 | 17,088 | 528 | 152,616 |

| Action | Additional gas |
|---|---:|
| Transfer, 0–16 recipients | 1,000 per recipient + 1,000,000 per absent account |
| Transfer with a positive effective delay | Also add 50,000 + 35,000 per recipient |
| ChangePolicy, first explicit policy | 1,000,000 + 2,048 per policy byte |
| ChangePolicy, replacement | 256 per proposed byte up to the active length, 2,048 per byte beyond it |
| Alert, raise, lower or clear | 5,000 including the alert read and log update |

**Standard payment (157-byte body)**

`16 × (157 + 2) + 3 × 48,384 + 1,000 + 500 + 4,000 + 2 × 1,000 = 155,196`

**Transfers.** One absent recipient raises the example to 1,155,196 gas.
A zero balance with a nonzero nonce counts as an existing account. A watchtower
delay alone raises the example to 275,196 gas. Delayed transfers prepay all
credits and accounts absent at inclusion, even if funded before release.
The transfer amounts remain spendable.

**Policies.** The first installation charge is separate from account creation.
Compare canonical byte lengths against the policy in force, even when replacing
a pending proposal. Shrinking earns no refund. Regrowth pays the higher rate
again. Activation is free.

## Release work

For delayed standard payments, **a block can release 13.8× as many as it
can queue**. The two budgets allow 1,635 new requests (275,196 gas each)
and 22,500 releases (20,000 gas each) in the same block if each payment
succeeds on its first check.

Releases use no transaction slots. Process due transfers before inclusion,
ordered by deadline then queue sequence.
Each examination costs 10,000 plus 4,000 per distinct watchtower checked.
Cancellation skips watchtowers. Payment, failure and cancellation each add
3,000 per listed recipient. The sender pays no further fee and gets no refund.

Stop at the first transfer whose full terminal cost exceeds the remaining
budget. Rescheduling consumes only the examination and watchtower charges.
With two recipients and one watchtower, payment costs 20,000, rescheduling
14,000 and cancellation 16,000.
