# Proving SLH-DSA-SHA2-128s signatures

A design note: how the authorization proof covers SLH-DSA-SHA2-128s signatures beside
SLH-BLAKE2s-128s ones, on the proving repo's SHA-256 custom gates, and why it is shaped so. The
tree, the circuits, their sizes and costs, and the alternatives not taken. The note describes
the two-scheme tree in the present tense, as the changes that implement it leave it; at its
base the tree is the one-scheme one `WORKING_DESIGN.md` describes (99 SLH-BLAKE2s-128s
signatures a leaf, four pinned digests, a verifier given bare entries), and those changes
update `WORKING_DESIGN.md` (8.1, 8.4, 8.8 to 8.10) as they land, so it describes the result
while this note keeps the reasoning and the measurements behind it. Numbers marked *measured*
are pinned by tests of `starknet-pq-circuit-proofs` that those changes add or update
(`slh_circuit_test`, `authorization_circuit_test`, `tree_circuits_test`) or come from the
proving repo's own tests; the rest are estimates, each with its formula.

## 1. The problem

A network accepts four signature schemes, and the proof covers a transaction only when every
one of its signatures is of a scheme the format proves a leaf of; the others travel whole
(8.4, 8.9). SLH-DSA-SHA2-128s is the FIPS 205 scheme with SHA-256; SLH-BLAKE2s-128s is the same
construction on BLAKE2s, which the proof covered first because BLAKE2s is what the proving
repo's circuits hash with. A devnet funds accounts of the four in turn, so a proof of
SLH-BLAKE2s-128s alone leaves three quarters of its transactions unproven, and one of both 128s
schemes half of them.

A SHA-256 compression on the generic gates is prohibitive: one SLH-DSA-SHA2-128s verification
on them takes 51,994,395 `qm31_ops`, 5,462,294 `eq`, 4,990,752 `triple_xor` and 1,972,120
`m31_to_u32` rows (*measured*: `test_sha2_128s_verifier_takes_these_rows` at the base, on the
generic-gate verifier), so a leaf of one signature would need a 2^26-row trace. The proving repo's SHA-256 custom gates change that. They
add three components, present in a proof only when the circuit uses them: `u32_add` (8 trace,
4 preprocessed and 20 interaction columns), `sha256_schedule` (656, 25, 72) and `sha256_rounds`
(536, 29, 64). One compression is 6 schedule, 16 rounds and 8 `u32_add` rows: 14,838 cells
(*measured*). A circuit that uses none of them proves byte for byte as before. The multiverifier
verifies a proof whose components include them, so a proof of a circuit on these gates folds
like any other.

An SLH-DSA-SHA2-128s verification is 3,999 compressions, by FIPS 205 (n = 16, h' = 9, d = 7,
a = 12, k = 14, w = 16, len = 35) and the circuit's shape, in which every WOTS+ chain runs all
w − 1 steps: 1 for the seeded prefix `PK.seed ‖ 0^48`, 4 for H_msg (two blocks for the inner
hash, two for the one MGF1 block), FORS 14 × (1 F + 12 H) + 4 (T_14 over 246 bytes), and 7
layers × (35 × 15 F + 10 (T_35 over 582 bytes) + 9 H). Under the seeded prefix an F or H input
is one block (38 or 54 bytes).

## 2. The tree: a leaf circuit per scheme, a subtree per scheme, one fold

A circuit has a fixed shape, so a leaf that could verify either scheme in each slot would pay
for both. Each scheme has a leaf circuit of its own, and a list is proven in a subtree per
scheme:

- **Partition.** The entries of a list are stably partitioned by scheme, in scheme tag order
  (SLH-DSA-SHA2-128s, tag 1, then SLH-BLAKE2s-128s, tag 2), each part in its original order.
- **Subtree.** Each non-empty part is cut into leaves of its scheme's size, the last leaf
  filled by repeating its last entry, and reduced by its scheme's leaf fold and then by the
  shared fold to a root in the folds' layout, as a one-scheme list was before.
- **Root.** With both parts present, the root is the fold of the two subtree roots, SHA2 left,
  which is exactly how two chain proofs combine. With one part, the root is that subtree's
  root. The root is always a fold proof, so chain proofs and their combination are unchanged.

```
list of a range, in block order
  │ stable partition by scheme tag
  ├─ SHA2 entries ──► leaves of 65 ──► leaf_fold_sha2 ──────► fold … ──► root_sha2
  └─ BLAKE entries ─► leaves of 99 ──► leaf_fold_blake2s ───► fold … ──► root_blake2s
                                                   root = fold(root_sha2, root_blake2s)
                                                   (or the one subtree's root)
```

A leaf's output is the authorization list hash of its entries; a fold's output is BLAKE2s of
the children's `circuit_hash ‖ output`. Neither changes with the scheme, so `AuthorizationEntry`
and the digest's preimage are those of the one-scheme tree. What ties an entry to its scheme is
the leaf: a leaf fixes its scheme's tag as a constant in the key-hash preimage it computes, so a
SHA2 leaf can only cover SHA2 keys, and a verifier told the wrong scheme for an entry computes
another tree and rejects. The verifier rebuilds the tree from the entries and their schemes
alone (`root_output`), with the five circuit hashes a format pins: a leaf and a leaf fold per
scheme, and the fold. A third scheme would add a leaf and a leaf fold the same way, nothing
else.

## 3. The SHA2 suite on big-endian words, never bytes

The generic-gate suite turned every word into bytes and back, which is where its `m31_to_u32`
and most of its `qm31_ops` went. On the custom gates a word is a canonical `(lo16, hi16, 0, 0)`
wire, so the suite works on words throughout:

- Nodes, the key and the signature are held as **big-endian words**, the digest's own. The
  witness packs the signature and key bytes big-endian for the SHA2 leaf, and the digest
  split, the WOTS+ digits and the key's words take the suite's word order as a parameter
  (`split_digest`, `KeyWords::from_bytes`), where they packed little-endian, BLAKE2s's order,
  alone.
- **ADRSc is 22 bytes: five words and a half.** Its first five words hold the layer, tree
  index, type, key pair and chain or height, every one a constant or a small value computed
  once per tree, chain or key pair from the digest's bits (the tree index is byte-shifted by
  the leading layer byte, so its three words are built from bit slices, 21 words per
  signature). The message starts two bytes in, on a limb boundary, so each block word is
  `(x.lo, y.hi)` of two aligned words: a limb swap, no byte ever, a few `qm31_ops` rows per
  shifted word.
- Padding words, the H_msg framing and the MGF1 counter are constants. The transaction hash's
  bytes, already range-checked for the list hash, pack into words by linear combination. The
  seeded prefix is compressed once per key.

*Measured* (`test_sha2_128s_verifier_takes_these_rows`, once the suite is on the gates): one
signature takes 188,557 `qm31_ops`, 4,240 `m31_to_u32` and 1,459 `eq` rows beside its 63,984
`sha256_rounds`, 23,994 `sha256_schedule` and 31,992 `u32_add` rows. The `qm31_ops` are the
limb shifts (about 22 rows an F) and the traversal's own arithmetic, which the BLAKE leaf pays
too: 4.3M cells, on the component's 23 columns, of a signature's 64M (section 5). Their one
effect is on the trace height: at 65 signatures they fill 12.3M rows, the leaf's largest
component, so its target is 2^24 and the leaf's Merkle trees are lifted to that height (past
258,000 rows a signature, 2^24 over 65, it would be 2^25). A `u32_limb_shift` gate in the
proving repo would remove the limb shifts, about two fifths of the rows (22 rows for each of
the 3,689 F), and bring the target and the lifted height down to 2^23: a few seconds of
hashing per leaf, and 23 columns on 2^23 rows fewer, about 4 percent of the leaf's cells. Not
worth a gate.

## 4. The SHA2 leaf fold verifies two leaf proofs

A SHA2 leaf proof has about 1,725 columns against the BLAKE leaf's 311, so a fold of two of
them costs more. *Measured* at the standard FRI parameters and the leaf targets of section 5
(`test_the_standard_fold_takes_these_rows_to_verify_two_sha2_leaf_proofs` pins the two-leaf
column; the one-leaf column was measured once and is not pinned, since no circuit verifies one
leaf proof):

| Rows to verify | two BLAKE leaves | two SHA2 leaves | one SHA2 leaf |
|---|---|---|---|
| `blake_g_gate` | 6,000,800 | 7,893,440 | 3,946,720 |
| `qm31_ops` | 4,061,835 | 7,437,587 | 3,720,110 |
| `m31_to_u32` | 1,087,622 | 1,475,402 | 737,701 |
| `triple_xor` | 600,080 | 789,344 | 394,672 |
| `eq` | 125,922 | 547,302 | 273,651 |

Two SHA2 leaves verify within 2^23 G-gate rows, so the folds' trace stays 2^23 and the SHA2 leaf
fold is a two-input fold like the BLAKE one. The shared fold layout grows from the one the
BLAKE leaves needed (`qm31_ops` 2^22, `eq` 2^17) to `qm31_ops` 2^23 and `eq` 2^20: 20 and 8
columns more on 2^23 rows, about a tenth of a fold's cells. Every fold of the tree, BLAKE or
SHA2, is re-keyed by it. A one-input wrapper of a SHA2 leaf proof, padded to the fold layout,
would not have spared that: it needs `eq` on 2^19 too, so it would also have changed the shared
layout, while costing a fold-size proof per SHA2 leaf instead of per two (section 10). The
fold's shape does not depend on values, so these rows cannot grow.

The insecure test format's folds, over its SHA2 leaf of one signature at 4 queries, take
254,080 G-gate rows (of its 2^18), 356,409 `qm31_ops`, 47,720 `m31_to_u32`, 25,408
`triple_xor` and 23,876 `eq`: its fold targets are `qm31_ops` 2^19, `m31_to_u32` 2^16,
`triple_xor` 2^15 and `eq` 2^15.

## 5. Sizes and costs

Rows of each component of a leaf of one signature (*measured*,
`test_each_signature_adds_the_same_rows` and `test_each_sha2_signature_adds_the_same_rows`;
each leaf pays 80 G-gate rows for its list hash, and a signature more adds 338,400 G-gate rows
to the BLAKE leaf and 63,984 `sha256_rounds` rows to the SHA2 one):

| Component | BLAKE leaf of one signature | SHA2 leaf of one signature |
|---|---|---|
| `blake_g_gate` | 338,480 | 240 (key hash, list hash) |
| `sha256_rounds` | 0 | 63,984 (16 × 3,999) |
| `sha256_schedule` | 0 | 23,994 (6 × 3,999) |
| `u32_add` | 0 | 31,992 (8 × 3,999) |
| `qm31_ops` | 68,651 | 188,958 |
| `triple_xor` | 33,848 | 24 |
| `m31_to_u32` | 4,120 | 4,368 |
| `eq` | 1,344 | 1,531 |

(*Measured* for the standard leaf of 65 signatures, by the same test: 4,158,960
`sha256_rounds`, 2,079,480 `u32_add`, 1,559,610 `sha256_schedule`, 12,255,147 `qm31_ops`,
283,920 `m31_to_u32`, 99,515 `eq`, 10,480 `blake_g_gate` and 1,048 `triple_xor` rows. The SHA
components, `m31_to_u32` and `eq` are 65 times the column; a signature more adds 160
`blake_g_gate` and 16 `triple_xor` rows, the 80 and 8 beyond that being the leaf's list hash,
and about 188,534 `qm31_ops`: 188,958 for one signature, 566,026 for three and 12,255,147 for
65, not exactly affine. A signature in the leaf takes 23 `qm31_ops` rows fewer than the
verifier alone (section 3) and more `m31_to_u32` and `eq`: the leaf adds the key hash and the
list entry around the verifier, and a circuit's rows are not the sum of its parts', since the
gates a context allocates depend on what it already holds, which is also why the leaf is not
affine in its signatures.)

A leaf's memory and time scale with its cells: each component's columns times its own padded
rows. The commitment's lifting sets only the height of the Merkle trees: smaller columns are
read at `index >> (lift − log)` when the leaves are hashed, and the quotients are lifted only as
they are accumulated (stwo's `vcs_lifted` and `quotient_ops`). So the largest component bounds
the leaf's trace height, and the cells say what it costs.

Cells per signature (columns of all three trees times rows): SHA2 about 64M (`sha256_rounds`
40.2M, `sha256_schedule` 18.1M, `u32_add` 1.0M, `qm31_ops` 4.3M); BLAKE about 42M
(`blake_g_gate` 38.9M, `triple_xor` 1.5M, `qm31_ops` 1.6M). **A SHA2 signature costs about 1.5
times a BLAKE one.** The measured 14,838 cells a compression against about 9,900 for a BLAKE2s
compression (80 G-gate rows of 115 columns plus its XORs) gives the same ratio, and the two
schemes verify about the same number of compressions (3,999 against 4,228 BLAKE2s block
updates).

`sha256_rounds` and `u32_add` fill together: at 2^22 and 2^21 rows they hold 65 signatures
(4,158,960 of 4,194,304 and 2,079,480 of 2,097,152), and a 66th fits neither. Doubling every
target would hold 131 but take about twice the memory, over a 128 GB worker. So the standard
format's leaves are:

| | SHA2 leaf | BLAKE leaf |
|---|---|---|
| signatures | 65 | 99 |
| `sha256_rounds` / `blake_g_gate` target | 2^22 | 2^25 |
| `sha256_schedule`, `u32_add` targets | 2^21, 2^21 | absent |
| `qm31_ops` target | 2^24 | 2^23 |
| `m31_to_u32`, `eq`, `blake_g_gate`, `triple_xor` | 2^19, 2^17, 2^14, 2^11 | 2^19, 2^20, 2^25, 2^22 |
| cells, padded | ~4.7G | ~4.3G (*measured* 93 GiB at the peak) |
| time per leaf | ~65 s (estimated) | 59 s (*measured*) |
| per signature with its share of the folds | ~1.4 s | 0.84 s (*measured*) |

A signature's share of the folds is n − 1 fold-size proofs of about 24 s over n leaves, as for
BLAKE ((59 + 24) / 99 = 0.84 s). So about 1.6 times the BLAKE cost per signature, folds
included. The BLAKE figures were measured on an e2-standard-32 before the SHA2 leaf and the
larger fold layout (8.1). Verification cost and proof size do not change: a node still checks
one fold-layout proof.

The insecure test format's SHA2 leaf holds one signature, with `sha256_rounds` 2^16,
`sha256_schedule` and `u32_add` 2^15, `qm31_ops` 2^18, `m31_to_u32` 2^13, `eq` 2^11,
`blake_g_gate` 2^8 and `triple_xor` 2^5; its trace is the 2^20 fixed column's, as the BLAKE
leaf's. Each leaf has a layout of its own, distinct from the folds'.

## 6. The node tells the verifier each entry's scheme

`ProofVerifier::range_digest` takes entries with their schemes
(`TaggedAuthorizationEntry { entry, scheme }`). The node has the scheme wherever it has the key:
a transaction list's entry carries its keys (`TxListEntry.keys`), each with its scheme in its
tag, and the entries are derived from those keys (`covered_entries`). The scheme travels
beside the hash in memory only: what is stored is the listed keys in each block's transaction
list and the signer bits of each transaction (`SignerKeys`), `TxListEntry::signer_keys_hash`
digests the listed keys, and no encoding changes. A node that syncs from proofs derives its
entries from the transaction lists it is given, which carry the keys, so no stored or sent form
needs the scheme beside the hash. The scheme is never a peer's word: a peer that lists a key of
another scheme lists another key, whose hash is another entry.

## 7. Formats and keys

Under the pre-release rule the standard format (tag 0) becomes the two-scheme tree in place: its
config has a leaf per scheme, in tag order, with the leaf's signatures and target sizes, and its
five circuit hashes and fold root are re-pinned, so proofs of the one-scheme tree do not verify
and a devnet is reset. The insecure test format (tag 255) has a SHA2 leaf of one signature too,
so every flow test covers both schemes on a laptop; its fold targets are sized from the measured
rows (section 4), as the standard's.

## 8. The prover process and its ranges

A transaction is covered when every signature is of SLH-DSA-SHA2-128s or SLH-BLAKE2s-128s
(`PROVEN_SCHEMES`). The worker protocol does not change: a signature carries its scheme, and a
worker refuses one of another scheme as it refuses one that does not verify.

A range is proven in a subtree per scheme, each padding its last leaf, so a range with few
signatures of a scheme pays a whole leaf of it. The range policy neither counts nor weights
signatures per scheme: `RANGE_MAX_SIGNATURES` counts covered signatures of either scheme alike.
A devnet's accounts take the four schemes in turn, so a range holds signatures of each proven
scheme, and a per-scheme threshold would only hold a range open longer (8.9).

## 9. Not measured yet

- **The standard SHA2 leaf's cost.** Proving it needs more memory than a 64 GB machine has.
  By its cells it is about a tenth over the BLAKE leaf's 93 GiB, with the five commitments a
  worker holds (the SHA2 leaf's 103 preprocessed columns add about 1.7 GB): near 104 GiB. The
  worker's memory limit in `deploy/` is set to 108 GiB against that estimate. The measurement,
  with `examples/authorization_proof_cost.rs` on an e2-standard-32, belongs in 8.1 beside the
  BLAKE leaf's, with the proving time and the proof size.

## 10. Alternatives not taken

- **A leaf that verifies either scheme.** A circuit has a fixed shape, so each slot would pay
  for both schemes (section 2).
- **A one-input wrapper of the SHA2 leaf proof.** It would have changed the shared fold layout
  as much and cost a fold-size proof per leaf instead of per two (section 4).
- **A 2^24-row fold trace.** It would have doubled the cost of every fold in the tree; two SHA2
  leaf proofs fit the 2^23 (section 4).
- **A SHA2 leaf of 131 signatures, every target doubled.** About twice the memory, over a
  128 GB worker (section 5).
- **A `u32_limb_shift` gate.** It would spare a few seconds of hashing per leaf and about 4
  percent of its cells (section 3).
- **A per-scheme range threshold or weight.** A range holds signatures of each scheme, and a
  threshold per scheme would only hold it open longer (section 8).
