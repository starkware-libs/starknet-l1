//! Serving `GetProvenRanges` (design §8.5), extending the proven chain from a listing (design
//! §8.4), dropping what a reorg reverts of it (design §8.6), and asking peers for proven
//! ranges (design §8.5).
//!
//! The serving tests write the rows of the proven chain straight into the node's storage. Their
//! blocks hold no transactions; the handler serves the records as they are stored and reads no
//! transaction, so the records there are made up to tell the blocks apart. The tests of
//! extending run on blocks with transactions, with a verifier of their own.

use crate::transaction::test_support::TEST_NETWORK;
use starknet_pq_ledger_core::{
    AccountPolicy, BoundedVec, Delay, KeyHash, LogicalKey, RoleLists, Triplet, hash_pair,
};

use crate::authorization_record::{AuthorizationRecord, KeyBits, SignerKeys};
use crate::block::RelayedBlock;
use crate::chain_proof::ChainProof;
use crate::checkpoint_cap::CheckpointCap;
use crate::config::NodeConfig;
use crate::executor::{Executor, SignedBody};
use crate::hash::{BlockHash, Digest, DomainTag, TxHash};
use crate::interval_size::IntervalSize;
use crate::message::Message;
use crate::node::fast_sync::{DerivedRange, listed_size};
use crate::node::interval_sync::INTERVAL_REPLY_TIMEOUT_SECS;
use crate::node::node_test::{
    FUNDS, NOW, OUR_NONCE, TestNode, announce, block_on, block_with_gas, connect_with_work,
    deliver, disconnects, funded, handshake, ip, messages_to, node_with, pool_peer, txs_reply,
};
use crate::node::{
    Action, DisconnectReason, ExtendProvenChainError, Node, PROOF_REQUEST_TIMEOUT_SECS,
    PROVEN_RANGES_ASK_INTERVAL_SECS, ProvenEndProof, ProvenHead,
};
use crate::peer::Direction;
use crate::proof_check::ProofCheckId;
use crate::proven_range::ProvenRange;
use crate::proven_ranges_reply::{
    ListedRange, ListedRanges, MAX_RECORDS_PER_REPLY, ProvenRangesReply, RangeListing,
};
use crate::range_digests_reply::{DigestListing, RangeDigestsReply};
use crate::retention::Retention;
use crate::rules::test_support::rules;
use crate::storage::{Storage, WriteOp};
use crate::transaction::test_support::{
    TEST_SCHEME, address, body, key_hash, key_hashes, policy, signed_by, signing_key, transaction,
};
use crate::transaction::{SignatureScheme, Transaction};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{
    AuthorizationEntry, CHECKPOINT_ENTRIES, ProofBytes, ProofOutput, TaggedAuthorizationEntry,
    authorization_list_hash,
};
use starknet_pq_pow::work::Work;

pub(crate) const FORMAT: u8 = 255;

fn owner(bits: u16) -> AuthorizationRecord {
    AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(bits).unwrap(),
        custody_keys: KeyBits::NONE,
    }
}

/// The records stored for the block at `height`: as many as its height, so that the blocks
/// differ and one has none short of height 1.
fn records_at(height: u64) -> Vec<AuthorizationRecord> {
    (0..height)
        .map(|index| owner(u16::try_from(height * 10 + index).unwrap()))
        .collect()
}

fn proof_bytes(byte: u8) -> ProofBytes {
    ProofBytes::new(vec![byte; 16]).expect("under the cap")
}

/// A node on a chain of five blocks after genesis, and a peer. Returns the hashes by height,
/// genesis first.
fn node_on_five_blocks() -> (TestNode, PeerId, Vec<BlockHash>) {
    let mut node = node_with(funded(&[(1, FUNDS)]));
    let peer = pool_peer(&mut node, 1);
    let mut hashes = vec![node.head().hash];
    for height in 1..=5 {
        let block: RelayedBlock = block_on(*hashes.last().unwrap(), &[], height);
        announce(&mut node, peer, &block);
        hashes.push(block.hash());
    }
    assert_eq!(node.head().height, Height(5));
    assert_eq!(node.head().hash, hashes[5]);
    (node, peer, hashes)
}

fn range(hashes: &[BlockHash], after_height: u64, last_height: u64) -> WriteOp {
    WriteOp::PutProvenRange {
        range: ProvenRange {
            after: hashes[usize::try_from(after_height).unwrap()],
            last: hashes[usize::try_from(last_height).unwrap()],
            last_height: Height(last_height),
            num_entries: last_height,
            digest: ProofOutput([u8::try_from(last_height).unwrap(); 32]),
        },
    }
}

fn chain_proof(hashes: &[BlockHash], last_height: u64) -> ChainProof {
    let byte = u8::try_from(last_height).unwrap();
    ChainProof {
        format: FORMAT,
        last: hashes[usize::try_from(last_height).unwrap()],
        last_height: Height(last_height),
        output: ProofOutput([byte; 32]),
        proof: proof_bytes(byte),
    }
}

/// Ranges 0 to 2, 2 to 3 and 3 to 5, the records of every block, a checkpoint at height 3 and
/// the latest chain proof at height 5.
fn write_proven_chain(node: &mut TestNode, hashes: &[BlockHash]) {
    let mut ops = vec![
        range(hashes, 0, 2),
        range(hashes, 2, 3),
        range(hashes, 3, 5),
        WriteOp::PutCheckpoint {
            chain_proof: chain_proof(hashes, 3),
        },
        WriteOp::PutChainProof {
            chain_proof: chain_proof(hashes, 5),
        },
    ];
    for height in 1..=5 {
        ops.push(WriteOp::PutBlockRecords {
            block_hash: hashes[usize::try_from(height).unwrap()],
            records: records_at(height),
        });
    }
    node.storage.write(ops);
}

fn listed(hashes: &[BlockHash], last_height: u64, record_heights: &[u64]) -> ListedRange {
    ListedRange {
        last: hashes[usize::try_from(last_height).unwrap()],
        records: record_heights
            .iter()
            .flat_map(|height| records_at(*height))
            .collect(),
    }
}

/// What the node answers `peer` asking from the block at `after`.
fn reply_from(node: &mut TestNode, peer: PeerId, after: BlockHash) -> ProvenRangesReply {
    node.handle_message(peer, Message::GetProvenRanges(after), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    match messages_to(&actions, peer).as_slice() {
        [Message::ProvenRanges(reply)] => reply.clone(),
        other => panic!("one ProvenRanges reply, got {other:?}"),
    }
}

fn ranges(listed_ranges: Vec<ListedRange>, proof_byte: u8) -> ProvenRangesReply {
    ProvenRangesReply::Ranges(
        RangeListing::new(listed_ranges, FORMAT, proof_bytes(proof_byte)).expect("a listing"),
    )
}

#[test]
fn a_node_lists_its_ranges_up_to_the_next_checkpoint_or_its_latest_chain_proof() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    // With nothing proven it lists nothing.
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ProvenRangesReply::Nothing
    );
    write_proven_chain(&mut node, &hashes);

    // From genesis: the two ranges up to the checkpoint at height 3, each with the records of
    // its blocks in chain order, and the checkpoint's proof, not the latest one.
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ranges(
            vec![listed(&hashes, 2, &[1, 2]), listed(&hashes, 3, &[3])],
            3
        )
    );
    // From inside the checkpoint's interval, at a range end: what is left of it.
    assert_eq!(
        reply_from(&mut node, peer, hashes[2]),
        ranges(vec![listed(&hashes, 3, &[3])], 3)
    );
    // From the checkpoint: no checkpoint lies ahead, so up to the latest chain proof.
    assert_eq!(
        reply_from(&mut node, peer, hashes[3]),
        ranges(vec![listed(&hashes, 5, &[4, 5])], 5)
    );
    // From the end of the latest chain proof: nothing.
    assert_eq!(
        reply_from(&mut node, peer, hashes[5]),
        ProvenRangesReply::Nothing
    );
}

#[test]
fn a_node_lists_nothing_from_a_block_that_starts_no_range_of_its_chain() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // Inside a range, a block the node does not know, and a block of a side chain.
    let side: RelayedBlock = block_on(hashes[1], &[], 77);
    announce(&mut node, peer, &side);
    assert_eq!(node.head().hash, hashes[5], "the side block does not win");
    for after in [hashes[1], hashes[4], BlockHash::from([9; 32]), side.hash()] {
        assert_eq!(
            reply_from(&mut node, peer, after),
            ProvenRangesReply::Nothing,
            "from {after:?}"
        );
    }
}

/// A write that breaks the proven chain of [`write_proven_chain`], given the chain's hashes.
type BreakingWrite = fn(&[BlockHash]) -> WriteOp;

#[test]
fn a_node_lists_nothing_where_its_rows_do_not_make_a_whole_listing() {
    // Each case breaks one thing between the block asked from and the proof's end.
    let cases: [(&str, BreakingWrite, u64); 5] = [
        (
            "the records of a block are missing",
            |hashes| WriteOp::DeleteBlockRecords {
                block_hash: hashes[2],
            },
            0,
        ),
        (
            "a range is missing",
            |hashes| WriteOp::DeleteProvenRange { after: hashes[2] },
            0,
        ),
        (
            "a range passes the checkpoint it should end at",
            |hashes| range(hashes, 2, 4),
            0,
        ),
        (
            "a range ends at a block that is not the chain's at its height",
            |hashes| WriteOp::PutProvenRange {
                range: ProvenRange {
                    after: hashes[3],
                    last: BlockHash::from([9; 32]),
                    last_height: Height(5),
                    num_entries: 0,
                    digest: ProofOutput([5; 32]),
                },
            },
            3,
        ),
        (
            "the chain proof ends at a block that is not the chain's at its height",
            |hashes| WriteOp::PutChainProof {
                chain_proof: ChainProof {
                    last: BlockHash::from([9; 32]),
                    ..chain_proof(hashes, 5)
                },
            },
            3,
        ),
    ];
    for (name, broken, after_height) in cases {
        let (mut node, peer, hashes) = node_on_five_blocks();
        write_proven_chain(&mut node, &hashes);
        node.storage.write(vec![broken(&hashes)]);
        assert_eq!(
            reply_from(
                &mut node,
                peer,
                hashes[usize::try_from(after_height).unwrap()]
            ),
            ProvenRangesReply::Nothing,
            "{name}"
        );
    }
}

#[test]
fn a_listing_that_would_pass_the_records_of_one_reply_is_not_sent() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // At the cap the listing goes out; one record more and it does not.
    let fill = |num_records: usize| WriteOp::PutBlockRecords {
        block_hash: hashes[4],
        records: vec![AuthorizationRecord::NotCovered; num_records],
    };
    let others = records_at(5).len();
    node.storage
        .write(vec![fill(MAX_RECORDS_PER_REPLY - others)]);
    match reply_from(&mut node, peer, hashes[3]) {
        ProvenRangesReply::Ranges(listing) => {
            assert_eq!(listing.ranges()[0].records.len(), MAX_RECORDS_PER_REPLY);
        }
        other => panic!("at the cap the listing is sent, got {other:?}"),
    }
    node.storage
        .write(vec![fill(MAX_RECORDS_PER_REPLY - others + 1)]);
    assert_eq!(
        reply_from(&mut node, peer, hashes[3]),
        ProvenRangesReply::Nothing
    );
}

#[test]
fn a_listing_that_would_pass_the_entries_of_one_reply_is_not_sent() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // At the cap the listing goes out; one entry more and it does not: the asker would refuse
    // it as its sender's fault.
    let with_entries = |num_entries: u64| WriteOp::PutProvenRange {
        range: ProvenRange {
            after: hashes[3],
            last: hashes[5],
            last_height: Height(5),
            num_entries,
            digest: ProofOutput([5; 32]),
        },
    };
    node.storage.write(vec![with_entries(CHECKPOINT_ENTRIES)]);
    assert_eq!(
        reply_from(&mut node, peer, hashes[3]),
        ranges(vec![listed(&hashes, 5, &[4, 5])], 5)
    );
    node.storage
        .write(vec![with_entries(CHECKPOINT_ENTRIES + 1)]);
    assert_eq!(
        reply_from(&mut node, peer, hashes[3]),
        ProvenRangesReply::Nothing
    );
}

#[test]
fn a_node_without_the_checkpoint_an_interval_ended_at_lists_past_it_to_its_next_proof() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // A checkpoint at height 2 as well: from genesis the listing ends there.
    node.storage.write(vec![WriteOp::PutCheckpoint {
        chain_proof: chain_proof(&hashes, 2),
    }]);
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ranges(vec![listed(&hashes, 2, &[1, 2])], 2)
    );

    // Without it, as on a node that dropped it, the next checkpoint the node holds is the one
    // at height 3: the listing from genesis goes on to there, under that checkpoint's proof.
    node.storage.write(vec![WriteOp::DeleteCheckpoint {
        last_height: Height(2),
    }]);
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ranges(
            vec![listed(&hashes, 2, &[1, 2]), listed(&hashes, 3, &[3])],
            3
        )
    );
}

/// `node`'s range from genesis to height 2 with `num_entries` entries in place of its own.
fn set_first_range_entries(node: &mut TestNode, hashes: &[BlockHash], num_entries: u64) {
    node.storage.write(vec![WriteOp::PutProvenRange {
        range: ProvenRange {
            after: hashes[0],
            last: hashes[2],
            last_height: Height(2),
            num_entries,
            digest: ProofOutput([2; 32]),
        },
    }]);
}

#[test]
fn ranges_that_pass_one_reply_before_the_next_proof_are_listed_without_it_as_far_as_they_fit() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // The next proof after genesis is the checkpoint at height 3, two ranges on. The second
    // has three entries: with three under the most entries of a reply in the first, the two
    // fit.
    set_first_range_entries(&mut node, &hashes, CHECKPOINT_ENTRIES - 3);
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ranges(
            vec![listed(&hashes, 2, &[1, 2]), listed(&hashes, 3, &[3])],
            3
        )
    );

    // With one entry more they do not: the first goes out alone, without the proof, which
    // ends past it.
    set_first_range_entries(&mut node, &hashes, CHECKPOINT_ENTRIES - 2);
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ProvenRangesReply::WithoutProof(
            ListedRanges::new(vec![listed(&hashes, 2, &[1, 2])]).unwrap()
        )
    );
    // From the first range's end on, the rest of the interval comes with the proof.
    assert_eq!(
        reply_from(&mut node, peer, hashes[2]),
        ranges(vec![listed(&hashes, 3, &[3])], 3)
    );
}

/// What the node answers `peer` asking for the digests of its ranges from the block at
/// `after`.
fn digests_from(node: &mut TestNode, peer: PeerId, after: BlockHash) -> RangeDigestsReply {
    node.handle_message(peer, Message::GetRangeDigests(after), NOW);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    match messages_to(&actions, peer).as_slice() {
        [Message::RangeDigests(reply)] => reply.clone(),
        other => panic!("one RangeDigests reply, got {other:?}"),
    }
}

/// The digests of the ranges of [`write_proven_chain`] that end at `last_heights`, with the
/// proof of that chain that ends at the last of them.
fn digests_to(last_heights: &[u8]) -> RangeDigestsReply {
    let digests = last_heights
        .iter()
        .map(|last_height| ProofOutput([*last_height; 32]))
        .collect();
    let proof = proof_bytes(*last_heights.last().unwrap());
    RangeDigestsReply::Digests(DigestListing::new(digests, FORMAT, proof).expect("digests"))
}

#[test]
fn a_node_gives_the_digests_of_its_ranges_up_to_the_next_checkpoint_or_its_latest_chain_proof() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    // With nothing proven it has none to give.
    assert_eq!(
        digests_from(&mut node, peer, hashes[0]),
        RangeDigestsReply::Nothing
    );
    write_proven_chain(&mut node, &hashes);

    // From genesis: of the two ranges up to the checkpoint at height 3, with its proof.
    assert_eq!(
        digests_from(&mut node, peer, hashes[0]),
        digests_to(&[2, 3])
    );
    // From a range end inside the checkpoint's interval: of what is left of it.
    assert_eq!(digests_from(&mut node, peer, hashes[2]), digests_to(&[3]));
    // From the checkpoint: up to the latest chain proof.
    assert_eq!(digests_from(&mut node, peer, hashes[3]), digests_to(&[5]));
    // Nothing from the end of the latest chain proof, from inside a range, or from a block
    // the node does not know.
    for after in [hashes[5], hashes[1], BlockHash::from([9; 32])] {
        assert_eq!(
            digests_from(&mut node, peer, after),
            RangeDigestsReply::Nothing,
            "from {after:?}"
        );
    }
    // Nor where a range is missing on the way to the proof.
    node.storage
        .write(vec![WriteOp::DeleteProvenRange { after: hashes[2] }]);
    assert_eq!(
        digests_from(&mut node, peer, hashes[0]),
        RangeDigestsReply::Nothing
    );
}

#[test]
fn more_ranges_before_the_next_proof_than_a_reply_has_digests_are_given_no_digests() {
    let (mut node, _, hashes) = node_on_five_blocks();
    write_proven_chain(&mut node, &hashes);
    // Two ranges lie before the checkpoint at height 3: a reply of two digests holds them,
    // and a reply of one does not hold the proof's ranges, so there is none.
    assert_eq!(
        node.range_digests_after(hashes[0], 2)
            .map(RangeDigestsReply::Digests),
        Some(digests_to(&[2, 3]))
    );
    assert_eq!(node.range_digests_after(hashes[0], 1), None);
}

#[test]
fn a_proven_ranges_reply_nobody_asked_for_is_ignored() {
    let (mut node, peer, hashes) = node_on_five_blocks();
    let before = node.metrics();
    for reply in [
        ProvenRangesReply::Nothing,
        ranges(vec![listed(&hashes, 2, &[1, 2])], 3),
    ] {
        node.handle_message(peer, Message::ProvenRanges(reply), NOW);
        assert!(node.drain_actions().is_empty());
    }
    assert_eq!(node.metrics(), before);
    assert_eq!(node.storage.proven_range(hashes[0]), None);
    assert_eq!(node.storage.chain_proof(), None);
}

// Extending the proven chain.

/// A verifier that hashes where the real one proves: a range's digest is the hash of its
/// entries, a fold the hash of its two inputs, and the only proof with an output is the
/// output's own bytes. Like a format, it proves some schemes alone: the test accounts'.
pub(crate) struct HashingVerifier;

impl ProofVerifier for HashingVerifier {
    fn format(&self) -> u8 {
        FORMAT
    }

    fn range_digest(&self, entries: &[TaggedAuthorizationEntry]) -> Option<ProofOutput> {
        hashed_digest(entries, TEST_SCHEME)
    }

    fn fold_output(&self, chain_output: &ProofOutput, range_digest: &ProofOutput) -> ProofOutput {
        ProofOutput(hash_pair(FOLD_TAG, &Digest(chain_output.0), &Digest(range_digest.0)).0)
    }

    fn verifies(&self, proof: &ProofBytes, output: &ProofOutput) -> bool {
        proof.as_slice() == output.0
    }
}

/// The hashing verifier's digest of `entries` under a format that proves `proven_scheme`
/// alone: the hash of the entries, and none for no entry or one of another scheme.
fn hashed_digest(
    entries: &[TaggedAuthorizationEntry],
    proven_scheme: SignatureScheme,
) -> Option<ProofOutput> {
    let is_proven = !entries.is_empty()
        && entries
            .iter()
            .all(|covered| covered.scheme == proven_scheme);
    is_proven.then(|| {
        let plain: Vec<AuthorizationEntry> = entries.iter().map(|covered| covered.entry).collect();
        ProofOutput(authorization_list_hash(&plain).0)
    })
}

const FOLD_TAG: DomainTag = DomainTag::new("TEST/FOLD");

/// The entry of `transaction`: its hash with the hash of its sender's one key.
fn entry(transaction: &Transaction) -> TaggedAuthorizationEntry {
    test_entry(
        transaction.tx_hash(TEST_NETWORK),
        transaction.authorization.sender()[0]
            .public_key()
            .key_hash(),
    )
}

/// The entry of `tx_hash` with `key_hash`, of a key of the test accounts' scheme.
pub(crate) fn test_entry(tx_hash: TxHash, key_hash: KeyHash) -> TaggedAuthorizationEntry {
    TaggedAuthorizationEntry {
        entry: AuthorizationEntry { tx_hash, key_hash },
        scheme: TEST_SCHEME,
    }
}

pub(crate) fn digest(transactions: &[&Transaction]) -> ProofOutput {
    let entries: Vec<TaggedAuthorizationEntry> = transactions.iter().map(|tx| entry(tx)).collect();
    HashingVerifier.range_digest(&entries).expect("entries")
}

pub(crate) fn fold(chain_output: ProofOutput, range_digest: ProofOutput) -> ProofOutput {
    HashingVerifier.fold_output(&chain_output, &range_digest)
}

/// The record of a transaction its sender's key signed.
pub(crate) const SIGNED: AuthorizationRecord = AuthorizationRecord::Covered {
    owner_keys: KeyBits::from_bits(1).unwrap(),
    custody_keys: KeyBits::NONE,
};

/// The keys of such a transaction, as executing its block finds them: the first key of its
/// account's policy.
pub(crate) const FIRST_KEY_SIGNED: SignerKeys = SignerKeys {
    owner_keys: KeyBits::from_bits(1).unwrap(),
    custody_keys: KeyBits::NONE,
};

/// A listing of `ranges`, each the height it ends at with its records, whose proof is the one
/// the hashing verifier accepts for `output`.
pub(crate) fn listing(
    hashes: &[BlockHash],
    ranges: &[(u64, &[AuthorizationRecord])],
    output: ProofOutput,
) -> RangeListing {
    RangeListing::new(listed_ranges(hashes, ranges), FORMAT, proof_of(output)).expect("a listing")
}

/// `ranges` as a peer lists them, each the height it ends at with its records.
pub(crate) fn listed_ranges(
    hashes: &[BlockHash],
    ranges: &[(u64, &[AuthorizationRecord])],
) -> Vec<ListedRange> {
    ranges
        .iter()
        .map(|(last_height, records)| ListedRange {
            last: hashes[usize::try_from(*last_height).unwrap()],
            records: records.to_vec(),
        })
        .collect()
}

/// The one proof the hashing verifier accepts for `output`.
fn proof_of(output: ProofOutput) -> ProofBytes {
    ProofBytes::new(output.0.to_vec()).expect("under the cap")
}

/// The accounts the genesis state of [`node_on_blocks_with_transactions`] funds, each with its
/// balance: the senders of its transactions and of the tests' later ones, and their recipient.
pub(crate) const FUNDED_ACCOUNTS: [(u8, u128); 7] = [
    (1, FUNDS),
    (2, FUNDS),
    (3, FUNDS),
    (4, FUNDS),
    (5, FUNDS),
    (6, FUNDS),
    (7, FUNDS),
];

/// A node with the hashing verifier on a chain of six blocks after genesis, and the hashes by
/// height. Blocks 1, 3, 4 and 6 hold the transactions returned, in this order: one, two, one
/// and one; blocks 2 and 5 hold none. Each is the first transaction of its account, signed by
/// the one key of its initial policy.
pub(crate) fn node_on_blocks_with_transactions() -> (TestNode, Vec<BlockHash>, Vec<Transaction>) {
    let mut node = node_with(funded(&FUNDED_ACCOUNTS));
    node.set_proof_verifier(Box::new(HashingVerifier));
    let peer = pool_peer(&mut node, 1);
    let txs = vec![
        transaction(1, 0, 1, 2, 10),
        transaction(4, 0, 1, 2, 10),
        transaction(3, 0, 1, 2, 10),
        transaction(5, 0, 1, 2, 10),
        transaction(6, 0, 1, 2, 10),
    ];
    let blocks: [&[usize]; 6] = [&[0], &[], &[1, 2], &[3], &[], &[4]];
    let mut hashes = vec![node.head().hash];
    for (salt, indexes) in (1..).zip(blocks) {
        let block_txs: Vec<&Transaction> = indexes.iter().map(|index| &txs[*index]).collect();
        for tx in &block_txs {
            deliver(&mut node, peer, tx);
        }
        let block = block_on(*hashes.last().unwrap(), &block_txs, salt);
        announce(&mut node, peer, &block);
        hashes.push(block.hash());
    }
    assert_eq!(node.head().hash, hashes[6]);
    (node, hashes, txs)
}

/// Account 8 has already installed account 9 as its guardian.
pub(crate) fn guarded_node(config: NodeConfig) -> TestNode {
    let key = LogicalKey::new(signing_key(8).public_key().clone(), None).unwrap();
    let row = Triplet::new(true, 1, Delay::TwoHours).unwrap();
    let policy = AccountPolicy::new(
        BoundedVec::new(vec![key]).unwrap(),
        BoundedVec::new(vec![row]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        Some(address(9)),
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    crate::node::node_test::node_with_policy(config, 8, policy)
}

pub(crate) fn config_with_a_guarded_account() -> NodeConfig {
    funded(&[(2, FUNDS), (8, FUNDS), (9, FUNDS)])
}

/// A node with the hashing verifier on a chain of two blocks after genesis, and the hashes
/// by height. Block 1 holds the first transaction of test account 9, a guardian. Block 2
/// holds the first transaction of the account it guards, a transfer signed by both, which
/// waits, and then the guardian's second transaction. The transactions are returned in that
/// order.
pub(crate) fn node_on_blocks_with_a_guarded_account() -> (TestNode, Vec<BlockHash>, Vec<Transaction>)
{
    let mut node = guarded_node(config_with_a_guarded_account());
    node.set_proof_verifier(Box::new(HashingVerifier));
    let peer = pool_peer(&mut node, 1);
    let guarded_body = body(8, 0, 1, 2, 10);
    let tx_hash = guarded_body.tx_hash(TEST_NETWORK);
    let co_signed = Transaction {
        body: guarded_body,
        authorization: RoleLists::from_single_signers(
            Some(signing_key(8).authorize_tx(&tx_hash).expect("a signature")),
            Some(signing_key(9).authorize_tx(&tx_hash).expect("a signature")),
        ),
    };
    let txs = vec![
        transaction(9, 0, 1, 2, 10),
        co_signed,
        transaction(9, 1, 1, 2, 10),
    ];
    let mut hashes = vec![node.head().hash];
    deliver(&mut node, peer, &txs[0]);
    let first = block_on(hashes[0], &[&txs[0]], 1);
    announce(&mut node, peer, &first);
    hashes.push(first.hash());
    // The gas of the second block is what the state asks of its transactions: one waits,
    // signed by two.
    let block_txs = [&txs[1], &txs[2]];
    let signers = block_txs.map(|tx| tx.authorization.signers());
    let signed: Vec<_> = block_txs
        .iter()
        .zip(&signers)
        .map(|(tx, signers)| SignedBody {
            body: &tx.body,
            signers,
        })
        .collect();
    let fields = Executor::new(0)
        .block_fields(
            &node.storage,
            &node.config().execution_params(),
            node.config().block_gas_limit,
            NOW + 2,
            &signed,
        )
        .expect("the release phase passes: the queue is empty");
    assert_eq!(
        fields.left_out,
        Vec::<usize>::new(),
        "both transactions are valid on the first block"
    );
    let gas = fields.gas_used;
    for tx in block_txs {
        deliver(&mut node, peer, tx);
    }
    let second = block_with_gas(hashes[1], &block_txs, 2, u128::from(gas.0));
    announce(&mut node, peer, &second);
    hashes.push(second.hash());
    assert_eq!(node.head().hash, hashes[2]);
    (node, hashes, txs)
}

/// The record of a transaction signed by the first key of its account and the first of its
/// guardian.
pub(crate) const CO_SIGNED: AuthorizationRecord = AuthorizationRecord::Covered {
    owner_keys: KeyBits::from_bits(1).unwrap(),
    custody_keys: KeyBits::from_bits(1).unwrap(),
};

/// The digests of the two ranges of [`node_on_blocks_with_a_guarded_account`], a block
/// each: of the guardian's first transaction, and of the co-signed one, the account's key
/// then the guardian's, with the guardian's second.
pub(crate) fn guarded_account_digests(txs: &[Transaction]) -> [ProofOutput; 2] {
    let entry_of =
        |tx: &Transaction, seed: u8| test_entry(tx.tx_hash(TEST_NETWORK), key_hash(seed));
    let second = [
        entry_of(&txs[1], 8),
        entry_of(&txs[1], 9),
        entry_of(&txs[2], 9),
    ];
    [
        digest(&[&txs[0]]),
        HashingVerifier.range_digest(&second).expect("entries"),
    ]
}

/// Account 5 has already added key 6. Either key can sign alone.
pub(crate) fn two_key_node(config: NodeConfig) -> TestNode {
    let policy = policy(&[5, 6], Delay::Zero, vec![]);
    crate::node::node_test::node_with_policy(config, 5, policy)
}

pub(crate) fn config_with_a_two_key_account() -> NodeConfig {
    funded(&[(2, FUNDS), (5, FUNDS)])
}

#[test]
fn test_a_co_signed_transaction_and_a_later_one_are_covered_under_the_policies_in_force() {
    let (mut node, hashes, txs) = node_on_blocks_with_a_guarded_account();
    node.config.replace_proven_signatures = true;
    // What executing the blocks found: the one key of each account, and of the guardian.
    let co_signed_keys = SignerKeys {
        owner_keys: KeyBits::from_bits(1).unwrap(),
        custody_keys: KeyBits::from_bits(1).unwrap(),
    };
    assert_eq!(
        node.storage.block_signer_keys(hashes[2]),
        Some(vec![co_signed_keys, FIRST_KEY_SIGNED])
    );
    // Genesis holds no transaction, and no row of keys: no range starts before it.
    assert_eq!(node.storage.main_chain_at(Height(0)), Some(hashes[0]));
    assert_eq!(node.storage.block_signer_keys(hashes[0]), None);
    let [first_digest, second_digest] = guarded_account_digests(&txs);
    let output = fold(first_digest, second_digest);
    let listed = |second_records: &[AuthorizationRecord], output| {
        listing(&hashes, &[(1, &[SIGNED]), (2, second_records)], output)
    };

    // A record that leaves out the guardian's key, or names a second key of it, is not the
    // record of the keys that signed.
    let co_signed_by = |custody_bits| AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(1).unwrap(),
        custody_keys: KeyBits::from_bits(custody_bits).unwrap(),
    };
    for record in [SIGNED, co_signed_by(0b10), co_signed_by(0b11)] {
        assert_eq!(
            node.extend_proven_chain(hashes[0], &listed(&[record, SIGNED], output)),
            Err(ExtendProvenChainError::NotTheListedKeys {
                tx_hash: txs[1].tx_hash(TEST_NETWORK),
                signer_keys: co_signed_keys,
            }),
            "{record:?}"
        );
    }
    // So is a guardian's bit on the transaction the guardian sent alone.
    assert_eq!(
        node.extend_proven_chain(hashes[0], &listed(&[CO_SIGNED, CO_SIGNED], output)),
        Err(ExtendProvenChainError::NotTheListedKeys {
            tx_hash: txs[2].tx_hash(TEST_NETWORK),
            signer_keys: FIRST_KEY_SIGNED,
        })
    );
    // A proof that covers the account's signature and not the guardian's is of other
    // entries.
    let owner_alone = fold(first_digest, digest(&[&txs[1], &txs[2]]));
    assert_eq!(
        node.extend_proven_chain(hashes[0], &listed(&[CO_SIGNED, SIGNED], owner_alone)),
        Err(ExtendProvenChainError::ProofRejected)
    );
    assert_eq!(node.proven_head().end, hashes[0]);

    assert_eq!(
        node.extend_proven_chain(hashes[0], &listed(&[CO_SIGNED, SIGNED], output)),
        Ok(())
    );
    assert_eq!(node.proven_head().end, hashes[2]);
    assert_eq!(
        stored_range(&node, &hashes, 1).map(|range| range.num_entries),
        Some(3)
    );
    // Each mark belongs to the keys listed for that transaction, the guardian's among them.
    node.tick(NOW);
    assert!(held_as_body_alone(&node, &txs[1], hashes[1]));
    assert!(held_as_body_alone(&node, &txs[2], hashes[1]));
    assert_guarded_entries(&node, hashes[2]);
}

/// The stored list names both keys for the co-signed transfer and only the guardian's
/// own key for its later transaction.
pub(crate) fn assert_guarded_entries(node: &TestNode, block_hash: BlockHash) {
    let entries = node.storage.block_txs(block_hash).unwrap();
    let [transfer, guardian] = entries.as_slice() else {
        panic!("the block lists two transactions");
    };
    assert_eq!(key_hashes(transfer.keys.sender()), [key_hash(8)]);
    assert_eq!(key_hashes(transfer.keys.guardian()), [key_hash(9)]);
    assert_eq!(key_hashes(guardian.keys.sender()), [key_hash(9)]);
    assert_eq!(key_hashes(guardian.keys.guardian()), []);
}

pub(crate) fn stored_range(
    node: &TestNode,
    hashes: &[BlockHash],
    after_height: u64,
) -> Option<ProvenRange> {
    node.storage
        .proven_range(hashes[usize::try_from(after_height).unwrap()])
}

#[test]
fn a_listing_over_held_blocks_extends_the_proven_chain_and_is_then_served() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[0],
            end_height: Height(0),
            since_checkpoint: IntervalSize::EMPTY,
        }
    );
    // Two ranges: blocks 1 to 3, with three transactions, and block 4, with one.
    let first_digest = digest(&[&txs[0], &txs[1], &txs[2]]);
    let second_digest = digest(&[&txs[3]]);
    let output = fold(first_digest, second_digest);
    let listed = listing(&hashes, &[(3, &[SIGNED; 3]), (4, &[SIGNED])], output);
    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));

    assert_eq!(
        stored_range(&node, &hashes, 0),
        Some(ProvenRange {
            after: hashes[0],
            last: hashes[3],
            last_height: Height(3),
            num_entries: 3,
            digest: first_digest,
        })
    );
    assert_eq!(
        stored_range(&node, &hashes, 3),
        Some(ProvenRange {
            after: hashes[3],
            last: hashes[4],
            last_height: Height(4),
            num_entries: 1,
            digest: second_digest,
        })
    );
    // One row of records per block, the blocks without transactions included.
    let records_of = |height: usize| node.storage.block_records(hashes[height]);
    assert_eq!(records_of(1), Some(vec![SIGNED]));
    assert_eq!(records_of(2), Some(vec![]));
    assert_eq!(records_of(3), Some(vec![SIGNED; 2]));
    assert_eq!(records_of(4), Some(vec![SIGNED]));
    assert_eq!(records_of(5), None);
    assert_eq!(
        node.storage.chain_proof(),
        Some(ChainProof {
            format: FORMAT,
            last: hashes[4],
            last_height: Height(4),
            output,
            proof: listed.proof().clone(),
        })
    );
    assert_eq!(node.storage.checkpoint_heights(), vec![]);
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[4],
            end_height: Height(4),
            since_checkpoint: IntervalSize {
                num_ranges: 2,
                num_records: 4,
                num_entries: 4,
            },
        }
    );
    // The signatures stay: the node verified them itself.
    for tx in &txs[..4] {
        assert_eq!(node.storage.tx(tx.tx_hash(TEST_NETWORK)), Some(tx.clone()));
    }

    // A peer that asks from genesis is sent the listing back.
    let peer = pool_peer(&mut node, 2);
    assert_eq!(
        reply_from(&mut node, peer, hashes[0]),
        ProvenRangesReply::Ranges(listed)
    );

    // The next range folds onto the output the chain proof ended with.
    let third_digest = digest(&[&txs[4]]);
    let next_output = fold(output, third_digest);
    let next = listing(&hashes, &[(6, &[SIGNED])], next_output);
    assert_eq!(node.extend_proven_chain(hashes[4], &next), Ok(()));
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.output),
        Some(next_output)
    );
    assert_eq!(node.proven_head().end, hashes[6]);
    assert_eq!(node.proven_head().since_checkpoint.num_ranges, 3);
    // A node that restarts finds the same proven head in its rows.
    let proven_head = node.proven_head();
    let restarted: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(restarted.proven_head(), proven_head);
}

#[test]
fn a_listing_that_does_not_hold_is_refused_and_nothing_is_written() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let first_digest = digest(&[&txs[0], &txs[1], &txs[2]]);
    let owner_bit_1 = AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(0b10).unwrap(),
        custody_keys: KeyBits::NONE,
    };
    let unsigned = AuthorizationRecord::Covered {
        owner_keys: KeyBits::NONE,
        custody_keys: KeyBits::NONE,
    };
    let co_signed = AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(1).unwrap(),
        custody_keys: KeyBits::from_bits(1).unwrap(),
    };
    let not_the_listed_keys = |tx: &Transaction| ExtendProvenChainError::NotTheListedKeys {
        tx_hash: tx.tx_hash(TEST_NETWORK),
        signer_keys: FIRST_KEY_SIGNED,
    };
    let side: RelayedBlock = block_on(hashes[2], &[], 77);
    let peer = pool_peer(&mut node, 2);
    announce(&mut node, peer, &side);
    let mut with_side = hashes.clone();
    with_side[3] = side.hash();
    let mut unknown = hashes.clone();
    unknown[3] = BlockHash::from([9; 32]);

    let cases: Vec<(&str, BlockHash, RangeListing, ExtendProvenChainError)> = vec![
        (
            "it starts past where the proven chain ends",
            hashes[2],
            listing(&hashes, &[(3, &[SIGNED; 2])], first_digest),
            ExtendProvenChainError::NotAtProvenEnd {
                proven_end: hashes[0],
            },
        ),
        (
            "a range ends at a block the node does not hold",
            hashes[0],
            listing(&unknown, &[(3, &[SIGNED; 3])], first_digest),
            ExtendProvenChainError::RangeNotOnChain { index: 0 },
        ),
        (
            "a range ends at a block of a side chain",
            hashes[0],
            listing(&with_side, &[(3, &[SIGNED; 3])], first_digest),
            ExtendProvenChainError::RangeNotOnChain { index: 0 },
        ),
        (
            "a range ends where the one before it does",
            hashes[0],
            listing(&hashes, &[(3, &[SIGNED; 3]), (3, &[])], first_digest),
            ExtendProvenChainError::RangeNotOnChain { index: 1 },
        ),
        (
            "a record is missing",
            hashes[0],
            listing(&hashes, &[(4, &[SIGNED; 2])], first_digest),
            ExtendProvenChainError::RecordCount { index: 0 },
        ),
        (
            "there is a record too many",
            hashes[0],
            listing(&hashes, &[(3, &[SIGNED; 4])], first_digest),
            ExtendProvenChainError::RecordCount { index: 0 },
        ),
        (
            "a record names a key that did not sign",
            hashes[0],
            listing(
                &hashes,
                &[(3, &[SIGNED, owner_bit_1, SIGNED])],
                first_digest,
            ),
            not_the_listed_keys(&txs[1]),
        ),
        (
            "a covered record names no key",
            hashes[0],
            listing(&hashes, &[(3, &[unsigned, SIGNED, SIGNED])], first_digest),
            not_the_listed_keys(&txs[0]),
        ),
        (
            "a record names a custodian's key",
            hashes[0],
            listing(&hashes, &[(3, &[SIGNED, SIGNED, co_signed])], first_digest),
            not_the_listed_keys(&txs[2]),
        ),
        (
            "a range has no entry: its blocks hold no transaction",
            hashes[0],
            listing(&hashes, &[(1, &[SIGNED]), (2, &[])], digest(&[&txs[0]])),
            ExtendProvenChainError::EmptyRange { index: 1 },
        ),
        (
            "a range has no entry: no transaction of it is covered",
            hashes[0],
            listing(
                &hashes,
                &[(1, &[AuthorizationRecord::NotCovered])],
                digest(&[&txs[0]]),
            ),
            ExtendProvenChainError::EmptyRange { index: 0 },
        ),
        (
            "the proof is of other entries",
            hashes[0],
            listing(&hashes, &[(3, &[SIGNED; 3])], digest(&[&txs[0], &txs[1]])),
            ExtendProvenChainError::ProofRejected,
        ),
    ];
    for (name, after, listed, refusal) in cases {
        assert_eq!(
            node.extend_proven_chain(after, &listed),
            Err(refusal),
            "{name}"
        );
        assert_eq!(node.proven_head().end, hashes[0], "{name}");
        assert_eq!(node.storage.chain_proof(), None, "{name}");
        assert_eq!(stored_range(&node, &hashes, 0), None, "{name}");
        assert_eq!(node.storage.block_records(hashes[1]), None, "{name}");
    }

    // A proof of another format, and a node with no verifier.
    let good = listing(&hashes, &[(3, &[SIGNED; 3])], first_digest);
    let other_format = RangeListing::new(good.ranges().to_vec(), 0, good.proof().clone()).unwrap();
    assert_eq!(
        node.extend_proven_chain(hashes[0], &other_format),
        Err(ExtendProvenChainError::WrongFormat { found: 0 })
    );
    node.proof_verifier = None;
    assert_eq!(
        node.extend_proven_chain(hashes[0], &good),
        Err(ExtendProvenChainError::NoVerifier)
    );
}

#[test]
fn a_listing_of_a_range_with_an_entry_of_a_scheme_the_format_does_not_prove_is_refused() {
    /// The hashing verifier of a format that proves SLH-DSA-SHA2-128s alone, not the test
    /// accounts' scheme.
    struct ProvesSha2Alone;

    impl ProofVerifier for ProvesSha2Alone {
        fn format(&self) -> u8 {
            HashingVerifier.format()
        }

        fn range_digest(&self, entries: &[TaggedAuthorizationEntry]) -> Option<ProofOutput> {
            hashed_digest(entries, SignatureScheme::SlhDsaSha2_128s)
        }

        fn fold_output(
            &self,
            chain_output: &ProofOutput,
            range_digest: &ProofOutput,
        ) -> ProofOutput {
            HashingVerifier.fold_output(chain_output, range_digest)
        }

        fn verifies(&self, proof: &ProofBytes, output: &ProofOutput) -> bool {
            HashingVerifier.verifies(proof, output)
        }
    }

    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    assert_ne!(TEST_SCHEME, SignatureScheme::SlhDsaSha2_128s);
    let first_digest = digest(&[&txs[0]]);
    let first_range = listing(&hashes, &[(1, &[SIGNED])], first_digest);
    node.set_proof_verifier(Box::new(ProvesSha2Alone));
    assert_eq!(
        node.extend_proven_chain(hashes[0], &first_range),
        Err(ExtendProvenChainError::UnprovenScheme { index: 0 })
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(node.storage.block_records(hashes[1]), None);
    // The same listing extends a node whose format proves the scheme.
    node.set_proof_verifier(Box::new(HashingVerifier));
    assert_eq!(node.extend_proven_chain(hashes[0], &first_range), Ok(()));
    assert_eq!(node.proven_head().end, hashes[1]);
}

#[test]
fn a_transaction_the_proof_does_not_cover_needs_the_signature_the_node_holds() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    // Of block 3's two transactions the proof covers the second alone.
    let records = [SIGNED, AuthorizationRecord::NotCovered, SIGNED];
    let output = digest(&[&txs[0], &txs[2]]);
    let listed = listing(&hashes, &[(3, &records)], output);

    // Held as its body alone, the first has no signature to stand on.
    let mut without_signature = node_on_blocks_with_transactions().0;
    without_signature.storage.write(vec![WriteOp::MarkProven {
        entry: TxListEntry::of_transaction(&txs[1], TEST_NETWORK),
        after: hashes[0],
    }]);
    assert_eq!(
        without_signature.extend_proven_chain(hashes[0], &listed),
        Err(ExtendProvenChainError::NotCoveredWithoutSignature {
            tx_hash: txs[1].tx_hash(TEST_NETWORK)
        })
    );

    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));
    assert_eq!(
        stored_range(&node, &hashes, 0).map(|range| range.num_entries),
        Some(2)
    );
    assert_eq!(
        node.storage.block_records(hashes[3]),
        Some(records[1..].to_vec())
    );
    assert_eq!(
        node.proven_head().since_checkpoint,
        IntervalSize {
            num_ranges: 1,
            num_records: 3,
            num_entries: 2,
        }
    );
}

/// Whether the node holds `tx` as its body alone, marked with the block `after` (design §8.7).
fn held_as_body_alone(node: &TestNode, tx: &Transaction, after: BlockHash) -> bool {
    let entry = TxListEntry::of_transaction(tx, TEST_NETWORK);
    node.storage.tx(entry.tx_hash).is_none()
        && node.storage.tx_body(entry.tx_hash) == Some(tx.body.clone())
        && node.storage.proven_by(&entry) == Some(after)
}

#[test]
fn a_node_set_to_replace_signatures_holds_what_its_proven_chain_covers_as_bodies_alone() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    node.config.replace_proven_signatures = true;
    // Blocks 1 to 3, of whose three transactions the proof covers the first and the last.
    let records = [SIGNED, AuthorizationRecord::NotCovered, SIGNED];
    let output = digest(&[&txs[0], &txs[2]]);
    let listed = listing(&hashes, &[(3, &records)], output);
    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));
    // The next tick replaces the covered ones. The one the proof does not cover keeps its
    // signature, and so do those past the proven chain.
    node.tick(NOW);
    assert!(held_as_body_alone(&node, &txs[0], hashes[0]));
    assert!(held_as_body_alone(&node, &txs[2], hashes[0]));
    for tx in [&txs[1], &txs[3], &txs[4]] {
        assert_eq!(node.storage.tx(tx.tx_hash(TEST_NETWORK)), Some(tx.clone()));
    }

    extend_by_one_range(
        &mut node,
        &hashes,
        3,
        4,
        1,
        fold(output, digest(&[&txs[3]])),
    );
    node.tick(NOW);
    assert!(held_as_body_alone(&node, &txs[3], hashes[3]));
    assert_eq!(
        node.storage.tx(txs[4].tx_hash(TEST_NETWORK)),
        Some(txs[4].clone())
    );
}

#[test]
#[should_panic(expected = "a block's records are one per transaction")]
fn replacing_signatures_over_a_records_row_shorter_than_its_block_is_a_broken_invariant() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    node.config.replace_proven_signatures = true;
    let records = [SIGNED, AuthorizationRecord::NotCovered, SIGNED];
    let listed = listing(&hashes, &[(3, &records)], digest(&[&txs[0], &txs[2]]));
    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));
    // A row the node wrote itself, one record per transaction, broken to hold none.
    node.storage.write(vec![WriteOp::PutBlockRecords {
        block_hash: hashes[1],
        records: Vec::new(),
    }]);
    node.tick(NOW);
}

#[test]
fn a_node_set_to_replace_signatures_at_a_start_does_so_for_the_ranges_it_proved_before() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, digests[0]);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, fold(at_3, digests[2]));
    // Not set to replace them, it keeps them.
    node.tick(NOW);
    for tx in &txs {
        assert_eq!(node.storage.tx(tx.tx_hash(TEST_NETWORK)), Some(tx.clone()));
    }

    // Started again and set to, it goes through its ranges from genesis, at most a range
    // past the one in which it read the records of the transactions a tick allows: one here.
    let mut config = node.config().clone();
    config.replace_proven_signatures = true;
    let mut node: TestNode = Node::new(config, node.into_storage(), rules(), NOW).unwrap();
    node.replace_signatures(1);
    assert!(held_as_body_alone(&node, &txs[0], hashes[0]));
    assert_eq!(
        node.storage.tx(txs[1].tx_hash(TEST_NETWORK)),
        Some(txs[1].clone())
    );
    node.replace_signatures(1);
    assert!(held_as_body_alone(&node, &txs[1], hashes[1]));
    assert!(held_as_body_alone(&node, &txs[2], hashes[1]));
    assert_eq!(
        node.storage.tx(txs[3].tx_hash(TEST_NETWORK)),
        Some(txs[3].clone())
    );
    node.replace_signatures(1);
    assert!(held_as_body_alone(&node, &txs[3], hashes[3]));
    // At the proven chain's end it stops: block 6 keeps its signature.
    node.replace_signatures(1);
    assert_eq!(node.replaced_signatures_to, (hashes[4], Height(4)));
    assert_eq!(
        node.storage.tx(txs[4].tx_hash(TEST_NETWORK)),
        Some(txs[4].clone())
    );
}

#[test]
fn a_node_keeps_the_proven_signatures_of_the_blocks_its_retention_keeps_them_for() {
    // Under a head at 6, with ranges that end at blocks 1, 3 and 4: for each retention, the
    // range end the node replaces signatures up to.
    for (retention, replaced_to) in [
        // Proven signatures stay for blocks 4 to 6, so the range that ends at 4 waits.
        (Retention::archive(3), 3),
        // They stay for blocks 3 to 6, so the range that ends at 3 waits too.
        (Retention::archive(4), 1),
        (Retention::full_archive(), 0),
        (Retention::unpruned(), 4),
    ] {
        let (mut node, hashes, txs) = node_on_blocks_with_transactions();
        node.config.replace_proven_signatures = true;
        node.config.retention = retention;
        let [digest_1, digest_2, digest_3, _] = four_digests(&txs);
        let at_3 = fold(digest_1, digest_2);
        extend_by_one_range(&mut node, &hashes, 0, 1, 1, digest_1);
        extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
        extend_by_one_range(&mut node, &hashes, 3, 4, 1, fold(at_3, digest_3));

        node.tick(NOW);

        assert_eq!(
            node.replaced_signatures_to,
            (
                hashes[replaced_to],
                Height(u64::try_from(replaced_to).unwrap())
            ),
            "{retention:?}"
        );
        // The transactions of blocks 1, 3 (two of them) and 4, each with the block its range
        // starts after and the height of its block.
        for (tx, after, height) in [
            (&txs[0], hashes[0], 1),
            (&txs[1], hashes[1], 3),
            (&txs[2], hashes[1], 3),
            (&txs[3], hashes[3], 4),
        ] {
            if height <= replaced_to {
                assert!(held_as_body_alone(&node, tx, after), "{retention:?}");
            } else {
                assert_eq!(
                    node.storage.tx(tx.tx_hash(TEST_NETWORK)),
                    Some(tx.clone()),
                    "{retention:?}"
                );
            }
        }
    }
}

#[test]
fn a_reverted_transaction_whose_signature_was_replaced_does_not_return_to_the_pool() {
    // The same reorg on a node that replaces the signatures and on one that keeps them.
    let digests = four_digests(&node_on_blocks_with_transactions().2);
    let at_3 = fold(digests[0], digests[1]);
    for replaces in [false, true] {
        let (mut node, hashes, txs) = node_on_blocks_with_transactions();
        node.config.replace_proven_signatures = replaces;
        extend_by_one_range(&mut node, &hashes, 0, 1, 1, digests[0]);
        extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
        extend_by_one_range(&mut node, &hashes, 3, 4, 1, fold(at_3, digests[2]));
        node.tick(NOW);
        assert_eq!(held_as_body_alone(&node, &txs[2], hashes[1]), replaces);

        // A branch from block 2 reverts blocks 3 to 6. Its first block holds the first of
        // block 3's transactions again, and block 6's, which no proof covered. Block 3's
        // second, the first of its sender's, is valid on the branch, and returns to the pool
        // only from the node that holds its signature.
        let branch = reorg_to_a_branch_on(&mut node, hashes[2], &[&txs[1], &txs[4]], 5);
        assert_eq!(
            node.pool().contains(txs[2].tx_hash(TEST_NETWORK)),
            !replaces
        );

        // The proven chain, back at block 1, goes on over the branch, and the node replaces
        // the signature of block 6's transaction once its new range is proven.
        let on_the_branch = RangeListing::new(
            vec![ListedRange {
                last: branch[1],
                records: vec![SIGNED; 2],
            }],
            FORMAT,
            ProofBytes::new(fold(digests[0], digest(&[&txs[1], &txs[4]])).0.to_vec()).unwrap(),
        )
        .unwrap();
        assert_eq!(node.extend_proven_chain(hashes[1], &on_the_branch), Ok(()));
        node.tick(NOW);
        assert_eq!(held_as_body_alone(&node, &txs[4], hashes[1]), replaces);
    }
}

#[test]
fn the_cap_on_entries_counts_the_listing_alone() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let listed = listing(&hashes, &[(1, &[SIGNED])], digest(&[&txs[0]]));
    // The count is of the listing alone, whatever the node's interval holds.
    node.proven_head.since_checkpoint.num_entries = CHECKPOINT_ENTRIES;
    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));
}

#[test]
fn a_listing_holds_at_most_the_entries_of_an_interval() {
    let hashes: Vec<BlockHash> = (0..3).map(|byte| BlockHash::from([byte; 32])).collect();
    let digests = [ProofOutput([1; 32]), ProofOutput([2; 32])];
    let listed = listing(&hashes, &[(1, &[]), (2, &[])], fold(digests[0], digests[1]));
    // The entries of a listing whose two ranges hold `num_entries`.
    let num_listed = |num_entries: [u64; 2]| {
        let derived_ranges =
            [(0, Height(1)), (1, Height(2))].map(|(index, last_height)| DerivedRange {
                range: ProvenRange {
                    after: hashes[index],
                    last: hashes[index + 1],
                    last_height,
                    num_entries: num_entries[index],
                    digest: digests[index],
                },
                block_records: Vec::new(),
            });
        listed_size(listed.ranges(), &derived_ranges).map(|size| size.num_entries)
    };
    // Exactly the number, and one entry more.
    assert_eq!(
        num_listed([CHECKPOINT_ENTRIES - 96, 96]),
        Ok(CHECKPOINT_ENTRIES)
    );
    assert_eq!(
        num_listed([CHECKPOINT_ENTRIES - 96, 97]),
        Err(ExtendProvenChainError::TooManyEntries {
            num_entries: CHECKPOINT_ENTRIES + 1
        })
    );
}

#[test]
fn no_listing_extends_a_proven_chain_that_ends_off_the_current_chain() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let at_1 = digest(&[&txs[0]]);
    let at_3 = fold(at_1, digest(&[&txs[1], &txs[2]]));
    let listed = listing(&hashes, &[(1, &[SIGNED]), (3, &[SIGNED; 2])], at_3);
    assert_eq!(node.extend_proven_chain(hashes[0], &listed), Ok(()));

    // A branch from block 2 with more work than the chain: blocks 3 to 6 are reverted. The
    // node drops the range that ended at block 3 (design §8.6); here its proven head is put
    // back there, as in a node whose rows were not cleaned.
    let peer = pool_peer(&mut node, 2);
    let mut branch = vec![hashes[2]];
    for salt in 50..55 {
        let block: RelayedBlock = block_on(*branch.last().unwrap(), &[], salt);
        announce(&mut node, peer, &block);
        branch.push(block.hash());
    }
    assert_eq!(node.head().hash, branch[5]);
    assert_eq!(node.proven_head().end, hashes[1]);
    node.proven_head.end = hashes[3];
    node.proven_head.end_height = Height(3);

    // A listing that starts at that end and goes on over the new branch is not taken: the
    // range it would store starts at a block that is not below it on the chain.
    let over_the_branch = RangeListing::new(
        vec![ListedRange {
            last: branch[5],
            records: vec![],
        }],
        FORMAT,
        ProofBytes::new(at_3.0.to_vec()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        node.extend_proven_chain(hashes[3], &over_the_branch),
        Err(ExtendProvenChainError::ProvenEndNotOnChain {
            proven_end: hashes[3]
        })
    );
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(stored_range(&node, &hashes, 3), None);
    assert_eq!(node.storage.block_records(branch[5]), None);
}

/// A full interval of `num_ranges` ranges: one entry more does not fit.
pub(crate) const fn full(num_ranges: u64) -> IntervalSize {
    IntervalSize {
        num_ranges,
        num_records: CHECKPOINT_ENTRIES,
        num_entries: CHECKPOINT_ENTRIES,
    }
}

#[test]
fn the_replaced_chain_proof_is_kept_as_a_checkpoint_when_its_interval_is_full() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = [
        digest(&[&txs[0]]),
        digest(&[&txs[1], &txs[2]]),
        digest(&[&txs[3]]),
        digest(&[&txs[4]]),
    ];
    let outputs = [
        digests[0],
        fold(digests[0], digests[1]),
        fold(fold(digests[0], digests[1]), digests[2]),
        fold(fold(fold(digests[0], digests[1]), digests[2]), digests[3]),
    ];

    // The first range, then a second that fits the interval: the chain proof is replaced.
    let first = listing(&hashes, &[(1, &[SIGNED])], outputs[0]);
    assert_eq!(node.extend_proven_chain(hashes[0], &first), Ok(()));
    node.proven_head.since_checkpoint = IntervalSize {
        num_ranges: 1,
        num_records: CHECKPOINT_ENTRIES - 2,
        num_entries: CHECKPOINT_ENTRIES - 2,
    };
    let second = listing(&hashes, &[(3, &[SIGNED; 2])], outputs[1]);
    assert_eq!(node.extend_proven_chain(hashes[1], &second), Ok(()));
    assert_eq!(node.storage.checkpoint_heights(), vec![]);
    assert_eq!(
        node.proven_head().since_checkpoint.num_entries,
        CHECKPOINT_ENTRIES
    );

    // The third would carry the interval past the number: the chain proof at height 3 is
    // kept, and the third range starts the next interval.
    let third = listing(&hashes, &[(4, &[SIGNED])], outputs[2]);
    assert_eq!(node.extend_proven_chain(hashes[3], &third), Ok(()));
    assert_eq!(node.storage.checkpoint_heights(), vec![Height(3)]);
    assert_eq!(
        node.storage.checkpoint(Height(3)),
        Some(ChainProof {
            format: FORMAT,
            last: hashes[3],
            last_height: Height(3),
            output: outputs[1],
            proof: second.proof().clone(),
        })
    );
    assert_eq!(
        node.proven_head().since_checkpoint,
        IntervalSize {
            num_ranges: 1,
            num_records: 1,
            num_entries: 1,
        }
    );

    // A second checkpoint, at height 4.
    node.proven_head.since_checkpoint = full(1);
    let fourth = listing(&hashes, &[(6, &[SIGNED])], outputs[3]);
    assert_eq!(node.extend_proven_chain(hashes[4], &fourth), Ok(()));
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(3), Height(4)]
    );
    // Every range keeps its digest, whatever checkpoints were made after it.
    for (after_height, range_digest) in [0, 1, 3, 4].into_iter().zip(digests) {
        assert_eq!(
            stored_range(&node, &hashes, after_height).map(|range| range.digest),
            Some(range_digest)
        );
    }
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.last_height),
        Some(Height(6))
    );

    // A node that restarts counts its interval from its last checkpoint.
    let restarted: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    assert_eq!(
        restarted.proven_head(),
        ProvenHead {
            end: hashes[6],
            end_height: Height(6),
            since_checkpoint: IntervalSize {
                num_ranges: 1,
                num_records: 1,
                num_entries: 1,
            },
        }
    );
}

#[test]
fn without_its_latest_chain_proof_a_node_folds_the_digests_onto_its_checkpoint() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = [
        digest(&[&txs[0]]),
        digest(&[&txs[1], &txs[2]]),
        digest(&[&txs[3]]),
        digest(&[&txs[4]]),
    ];
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    assert_eq!(
        node.extend_proven_chain(hashes[0], &listing(&hashes, &[(1, &[SIGNED])], at_1)),
        Ok(())
    );
    node.proven_head.since_checkpoint = full(1);
    // A checkpoint at height 1, then ranges to heights 3 and 4.
    let two_ranges = listing(&hashes, &[(3, &[SIGNED; 2]), (4, &[SIGNED])], at_4);
    assert_eq!(node.extend_proven_chain(hashes[1], &two_ranges), Ok(()));
    assert_eq!(node.storage.checkpoint_heights(), vec![Height(1)]);

    // The chain proof at height 4 is gone, as after a reorg that reverted what came after:
    // the output there is the checkpoint's with the two digests folded on.
    node.storage.write(vec![WriteOp::DeleteChainProof]);
    let last = listing(&hashes, &[(6, &[SIGNED])], at_6);
    let mut restarted =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    restarted.set_proof_verifier(Box::new(HashingVerifier));
    assert_eq!(restarted.proven_head().end, hashes[4]);
    assert_eq!(restarted.extend_proven_chain(hashes[4], &last), Ok(()));
    assert_eq!(
        restarted.storage.chain_proof().map(|proof| proof.output),
        Some(at_6)
    );
    // No chain proof ended the interval, so none became a checkpoint.
    assert_eq!(restarted.storage.checkpoint_heights(), vec![Height(1)]);
}

// Reorgs of the proven chain.

/// The digests of the four ranges the reorg tests prove on the chain of
/// [`node_on_blocks_with_transactions`], which end at heights 1, 3, 4 and 6.
pub(crate) fn four_digests(txs: &[Transaction]) -> [ProofOutput; 4] {
    [
        digest(&[&txs[0]]),
        digest(&[&txs[1], &txs[2]]),
        digest(&[&txs[3]]),
        digest(&[&txs[4]]),
    ]
}

/// Extends the proven chain by one range, from the block at `after_height` to the one at
/// `last_height`, whose transactions are all signed, under the chain proof with `output`.
pub(crate) fn extend_by_one_range(
    node: &mut TestNode,
    hashes: &[BlockHash],
    after_height: u64,
    last_height: u64,
    num_txs: usize,
    output: ProofOutput,
) {
    let listed = listing(hashes, &[(last_height, &vec![SIGNED; num_txs])], output);
    assert_eq!(
        node.extend_proven_chain(hashes[usize::try_from(after_height).unwrap()], &listed),
        Ok(())
    );
}

/// Moves the node to a branch of `num_blocks` blocks on `parent`, the first of which holds
/// `first_block_txs`: enough blocks to hold more work than the chain it leaves. Returns the
/// branch's hashes, `parent` first.
fn reorg_to_a_branch_on(
    node: &mut TestNode,
    parent: BlockHash,
    first_block_txs: &[&Transaction],
    num_blocks: u64,
) -> Vec<BlockHash> {
    let peer = pool_peer(node, 9);
    let mut branch = vec![parent];
    for index in 0..num_blocks {
        let block_txs = if index == 0 { first_block_txs } else { &[] };
        let block: RelayedBlock = block_on(*branch.last().unwrap(), block_txs, 50 + index);
        announce(node, peer, &block);
        branch.push(block.hash());
    }
    assert_eq!(node.head().hash, *branch.last().unwrap(), "the branch wins");
    branch
}

#[test]
fn a_reorg_drops_the_ranges_it_reverts_and_the_node_goes_on_from_those_below() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);

    // A reorg above the proven chain's end takes nothing from it.
    let above = reorg_to_a_branch_on(&mut node, hashes[4], &[], 3);
    assert_eq!(node.proven_head().end, hashes[4]);
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.last),
        Some(hashes[4])
    );
    assert_eq!(
        node.proven_end_proof(),
        ProvenEndProof::Held(node.storage.chain_proof().unwrap())
    );
    // Back on the first chain, which the node still holds, by two more blocks on it: one
    // more than the branch has.
    let mut hashes = hashes;
    let peer = pool_peer(&mut node, 8);
    for salt in 30..32 {
        let block: RelayedBlock = block_on(*hashes.last().unwrap(), &[], salt);
        announce(&mut node, peer, &block);
        hashes.push(block.hash());
    }
    assert_eq!(node.head().hash, hashes[8], "longer than {above:?}");
    extend_by_one_range(&mut node, &hashes, 4, 6, 1, at_6);

    // A branch from block 4 reverts blocks 5 to 8, and with block 6 the range that ends
    // there: the range, its blocks' records and the chain proof go; the ranges below stay.
    let branch = reorg_to_a_branch_on(&mut node, hashes[4], &[&txs[4]], 5);
    assert_eq!(stored_range(&node, &hashes, 4), None);
    assert_eq!(node.storage.block_records(hashes[5]), None);
    assert_eq!(node.storage.block_records(hashes[6]), None);
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
    assert_eq!(
        stored_range(&node, &hashes, 3).map(|range| range.digest),
        Some(digests[2])
    );
    assert_eq!(node.storage.block_records(hashes[4]), Some(vec![SIGNED]));
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[4],
            end_height: Height(4),
            since_checkpoint: IntervalSize {
                num_ranges: 3,
                num_records: 4,
                num_entries: 4,
            },
        }
    );
    // With no chain proof and no checkpoint it lists nothing for now.
    let asker = pool_peer(&mut node, 3);
    assert_eq!(
        reply_from(&mut node, asker, hashes[0]),
        ProvenRangesReply::Nothing
    );

    // The branch's first block holds the transaction block 6 held. Its range folds onto the
    // digests the node kept, and the node lists its proven chain again.
    let on_the_branch = RangeListing::new(
        vec![ListedRange {
            last: branch[1],
            records: vec![SIGNED],
        }],
        FORMAT,
        ProofBytes::new(at_6.0.to_vec()).unwrap(),
    )
    .unwrap();
    assert_eq!(node.extend_proven_chain(hashes[4], &on_the_branch), Ok(()));
    assert_eq!(node.proven_head().end, branch[1]);
    assert_eq!(
        reply_from(&mut node, asker, hashes[4]),
        ProvenRangesReply::Ranges(on_the_branch)
    );
}

#[test]
fn a_reorg_below_the_last_checkpoint_falls_back_to_the_one_before() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    // Checkpoints at heights 1 and 4: the interval between them holds two ranges.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);
    node.proven_head.since_checkpoint = full(2);
    extend_by_one_range(&mut node, &hashes, 4, 6, 1, at_6);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(1), Height(4)]
    );

    // A branch from block 3 reverts block 4, where the last checkpoint ends: it goes, with
    // the range that ends there and the one after. The range to height 3 stays, with the
    // digest the node kept for it.
    let branch = reorg_to_a_branch_on(&mut node, hashes[3], &[&txs[3]], 4);
    assert_eq!(node.storage.checkpoint_heights(), vec![Height(1)]);
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(stored_range(&node, &hashes, 3), None);
    assert_eq!(stored_range(&node, &hashes, 4), None);
    assert_eq!(
        stored_range(&node, &hashes, 1).map(|range| range.digest),
        Some(digests[1])
    );
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[3],
            end_height: Height(3),
            since_checkpoint: IntervalSize {
                num_ranges: 1,
                num_records: 2,
                num_entries: 2,
            },
        }
    );
    // The next range verifies from the checkpoint at height 1 and that digest.
    let on_the_branch = RangeListing::new(
        vec![ListedRange {
            last: branch[1],
            records: vec![SIGNED],
        }],
        FORMAT,
        ProofBytes::new(at_4.0.to_vec()).unwrap(),
    )
    .unwrap();
    assert_eq!(node.extend_proven_chain(hashes[3], &on_the_branch), Ok(()));
    assert_eq!(node.proven_head().end, branch[1]);
}

#[test]
fn a_reorg_below_every_checkpoint_leaves_the_ranges_under_the_fork_with_no_proof_at_their_end() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    // Checkpoints at heights 3 and 4.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    node.proven_head.since_checkpoint = full(2);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 4, 6, 1, at_6);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(3), Height(4)]
    );

    // A branch from block 2 reverts block 3: both checkpoints go, with every range from the
    // one that held block 3. The range to height 1 is below the fork and stays, though the
    // node holds no proof that ends there or below.
    let branch = reorg_to_a_branch_on(&mut node, hashes[2], &[&txs[1], &txs[2]], 5);
    assert_eq!(node.storage.checkpoint_heights(), vec![]);
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
    for after_height in [1, 3, 4] {
        assert_eq!(stored_range(&node, &hashes, after_height), None);
    }
    for block_hash in &hashes[2..] {
        assert_eq!(node.storage.block_records(*block_hash), None);
    }
    assert_eq!(node.storage.block_records(hashes[1]), Some(vec![SIGNED]));
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[1],
            end_height: Height(1),
            since_checkpoint: IntervalSize {
                num_ranges: 1,
                num_records: 1,
                num_entries: 1,
            },
        }
    );
    // With no proof it lists nothing for now.
    let asker = pool_peer(&mut node, 3);
    assert_eq!(
        reply_from(&mut node, asker, hashes[0]),
        ProvenRangesReply::Nothing
    );

    // The branch's first block holds the transactions block 3 held: the range to it folds
    // onto the digest the node kept, which is the output it computes from genesis.
    let on_the_branch = RangeListing::new(
        vec![ListedRange {
            last: branch[1],
            records: vec![SIGNED; 2],
        }],
        FORMAT,
        ProofBytes::new(at_3.0.to_vec()).unwrap(),
    )
    .unwrap();
    assert_eq!(node.extend_proven_chain(hashes[1], &on_the_branch), Ok(()));
    assert_eq!(node.proven_head().end, branch[1]);
    let chain_proof = node.storage.chain_proof().unwrap();
    assert_eq!(chain_proof.output, at_3);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Held(chain_proof));
}

/// Adds a seventh block to the chain of [`node_on_blocks_with_transactions`], with one
/// transaction, for a fifth range. Returns the transaction.
fn add_a_seventh_block(node: &mut TestNode, hashes: &mut Vec<BlockHash>) -> Transaction {
    let peer = pool_peer(node, 8);
    let fifth_tx = transaction(7, 0, 1, 2, 10);
    deliver(node, peer, &fifth_tx);
    let seventh: RelayedBlock = block_on(hashes[6], &[&fifth_tx], 7);
    announce(node, peer, &seventh);
    hashes.push(seventh.hash());
    fifth_tx
}

#[test]
fn a_node_takes_its_proven_chain_back_to_its_last_checkpoint_when_told() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    // With no checkpoint, back to genesis.
    node.rewind_proven_chain_to_last_checkpoint();
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(stored_range(&node, &hashes, 0), None);
    assert_eq!(node.storage.block_records(hashes[1]), None);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);

    // With a checkpoint at height 1 and two ranges after it, back to the checkpoint, whose
    // proof is then the one the proven chain ends with.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);
    assert_eq!(
        node.proven_end_proof(),
        ProvenEndProof::Held(node.storage.chain_proof().unwrap())
    );
    node.rewind_proven_chain_to_last_checkpoint();
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[1],
            end_height: Height(1),
            since_checkpoint: IntervalSize::EMPTY,
        }
    );
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(stored_range(&node, &hashes, 1), None);
    assert_eq!(stored_range(&node, &hashes, 3), None);
    assert_eq!(node.storage.block_records(hashes[3]), None);
    assert_eq!(node.storage.block_records(hashes[1]), Some(vec![SIGNED]));
    let checkpoint = node.storage.checkpoint(Height(1)).unwrap();
    assert_eq!(checkpoint.output, at_1);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Held(checkpoint));
    // And it goes on from the checkpoint.
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    assert_eq!(node.proven_head().end, hashes[3]);
}

// Dropping old checkpoints.

/// A node set to keep two checkpoints, on the chain of [`node_on_blocks_with_transactions`]
/// with a seventh block, whose proven chain made checkpoints at heights 1, 4 and 6 and ends
/// at height 7: the checkpoint at height 1 went when the one at height 6 was made. Returns the
/// hashes by height, and the outputs of the chain proofs that end at heights 1, 3, 4, 6 and 7.
fn node_that_dropped_its_first_checkpoint() -> (TestNode, Vec<BlockHash>, [ProofOutput; 5]) {
    let (mut node, mut hashes, txs) = node_on_blocks_with_transactions();
    let fifth_tx = add_a_seventh_block(&mut node, &mut hashes);
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    let at_7 = fold(at_6, digest(&[&fifth_tx]));
    node.config.checkpoint_cap = Some(CheckpointCap::new(2).unwrap());
    // Checkpoints at heights 1 and 4: at the cap, both stay.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);
    node.proven_head.since_checkpoint = full(2);
    extend_by_one_range(&mut node, &hashes, 4, 6, 1, at_6);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(1), Height(4)]
    );
    // A third, at height 6, is one past the cap: the oldest goes in the write that makes it.
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 6, 7, 1, at_7);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(4), Height(6)]
    );
    (node, hashes, [at_1, at_3, at_4, at_6, at_7])
}

#[test]
fn a_node_set_to_keep_some_checkpoints_drops_its_oldest_and_lists_from_where_it_still_can() {
    let (mut node, hashes, [_, _, at_4, at_6, _]) = node_that_dropped_its_first_checkpoint();
    assert_eq!(node.storage.checkpoint(Height(1)), None);
    assert_eq!(
        node.storage.checkpoint(Height(4)).map(|proof| proof.output),
        Some(at_4)
    );
    // Only the checkpoint's proof went: the ranges up to it and the records of their blocks
    // stay, and the proven chain ends where it did.
    assert_eq!(
        stored_range(&node, &hashes, 0).map(|range| range.last),
        Some(hashes[1])
    );
    assert_eq!(node.storage.block_records(hashes[1]), Some(vec![SIGNED]));
    assert_eq!(node.proven_head().end, hashes[7]);

    // From the end of the checkpoint it dropped, it lists the interval to the next one, and
    // from the one after that as a node that dropped nothing.
    let asker = pool_peer(&mut node, 3);
    let to_height_4 = listing(&hashes, &[(3, &[SIGNED; 2]), (4, &[SIGNED])], at_4);
    assert_eq!(
        reply_from(&mut node, asker, hashes[1]),
        ProvenRangesReply::Ranges(to_height_4)
    );
    assert_eq!(
        reply_from(&mut node, asker, hashes[4]),
        ProvenRangesReply::Ranges(listing(&hashes, &[(6, &[SIGNED])], at_6))
    );

    // From genesis it has no proof nearer than the checkpoint at height 4. These three ranges
    // fit a reply, so it lists them under that proof, and a node at genesis on the same chain
    // takes the listing.
    let ProvenRangesReply::Ranges(from_genesis) = reply_from(&mut node, asker, hashes[0]) else {
        panic!("the ranges up to the checkpoint at height 4 fit a reply");
    };
    assert_eq!(
        from_genesis,
        listing(
            &hashes,
            &[(1, &[SIGNED]), (3, &[SIGNED; 2]), (4, &[SIGNED])],
            at_4
        )
    );
    let (mut at_genesis, _, _) = node_on_blocks_with_transactions();
    assert_eq!(
        at_genesis.extend_proven_chain(hashes[0], &from_genesis),
        Ok(())
    );
    assert_eq!(at_genesis.proven_head().end, hashes[4]);
}

#[test]
fn a_cap_set_on_a_node_that_holds_more_checkpoints_takes_effect_at_its_next_one() {
    let (mut node, mut hashes, txs) = node_on_blocks_with_transactions();
    let fifth_tx = add_a_seventh_block(&mut node, &mut hashes);
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    let at_6 = fold(at_4, digests[3]);
    let at_7 = fold(at_6, digest(&[&fifth_tx]));
    // With no cap, a checkpoint at each of heights 1, 3 and 4.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 1, 3, 2, at_3);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 3, 4, 1, at_4);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 4, 6, 1, at_6);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(1), Height(3), Height(4)]
    );

    // Set to keep two, the node holds three until it makes its next one, at height 6: then
    // every one past the cap goes at once.
    node.config.checkpoint_cap = Some(CheckpointCap::new(2).unwrap());
    assert_eq!(node.storage.checkpoint_heights().len(), 3);
    node.proven_head.since_checkpoint = full(1);
    extend_by_one_range(&mut node, &hashes, 6, 7, 1, at_7);
    assert_eq!(
        node.storage.checkpoint_heights(),
        vec![Height(4), Height(6)]
    );
}

// Asking for proven ranges.

/// The requests for proven ranges among `actions`, each with the peer it goes to, in the
/// order they were sent.
fn proven_ranges_requests(actions: &[Action]) -> Vec<(PeerId, BlockHash)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Send {
                peer,
                message: Message::GetProvenRanges(after),
            } => Some((*peer, *after)),
            _ => None,
        })
        .collect()
}

/// What the node asks for proven ranges on a tick at `now`, and of whom.
fn asked_on_tick(node: &mut TestNode, now: u64) -> Vec<(PeerId, BlockHash)> {
    node.tick(now);
    proven_ranges_requests(&node.drain_actions())
}

/// The node's actions since they were last drained, with each proof it asked to have verified
/// checked by the hashing verifier and the verdict given back at once, as a transport does
/// later: the actions the verdicts caused follow, and no [`Action::VerifyProof`] is left.
pub(crate) fn actions_with_proofs_checked(node: &mut TestNode) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut unchecked = node.drain_actions();
    while !unchecked.is_empty() {
        for action in unchecked {
            match action {
                Action::VerifyProof {
                    check,
                    proof,
                    output,
                } => {
                    let verifies = HashingVerifier.verifies(&proof, &output);
                    assert_eq!(node.proof_verified(check, verifies, NOW), None);
                }
                other => actions.push(other),
            }
        }
        unchecked = node.drain_actions();
    }
    actions
}

/// The proofs the node asked to have verified among `actions`, by the names of the checks.
fn proof_checks(actions: &[Action]) -> Vec<ProofCheckId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::VerifyProof { check, .. } => Some(*check),
            _ => None,
        })
        .collect()
}

/// The node's actions on a `ProvenRanges` reply from `peer`, the proof it asks to have
/// verified checked at once ([`actions_with_proofs_checked`]).
fn replied(node: &mut TestNode, peer: PeerId, reply: ProvenRangesReply) -> Vec<Action> {
    node.handle_message(peer, Message::ProvenRanges(reply), NOW);
    actions_with_proofs_checked(node)
}

/// The peer [`node_on_blocks_with_transactions`] connects.
const FIRST_PEER: PeerId = PeerId(1);

#[test]
fn a_synced_node_with_a_verifier_asks_a_peer_and_extends_its_proven_chain_by_the_reply() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    let at_6 = fold(fold(at_3, digests[2]), digests[3]);
    // From where its proven chain ends: genesis.
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    // One request at a time.
    assert_eq!(asked_on_tick(&mut node, NOW + 1), vec![]);

    // The reply is one interval of the peer's; the node asks for the next at once.
    let first = listing(&hashes, &[(1, &[SIGNED]), (3, &[SIGNED; 2])], at_3);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(first));
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_head().end, hashes[3]);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(FIRST_PEER, hashes[3])]
    );
    let second = listing(&hashes, &[(4, &[SIGNED]), (6, &[SIGNED])], at_6);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(second));
    assert_eq!(node.proven_head().end, hashes[6]);
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.output),
        Some(at_6)
    );
    // Its proven chain ends at its head: nothing to ask for, now or later.
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
}

#[test]
fn a_new_inbound_peer_is_asked_for_proven_ranges_only_when_no_established_peer_is_connected() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    node.config.inbound_tx_wait_secs = 10;
    let new = PeerId(2);
    node.peer_connected(new, ip(new.0), Direction::Inbound, OUR_NONCE, NOW);
    let handshake = handshake(&node, true, Work::from(2));
    node.handle_message(new, handshake, NOW);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Nothing);
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    // The established peer is not to be asked again yet, and the new one is left out.
    assert_eq!(asked_on_tick(&mut node, NOW + 1), vec![]);

    // A peer the node dialed is not established before its `Handshake`.
    node.peer_disconnected(FIRST_PEER, NOW + 1);
    let dialed = PeerId(3);
    node.peer_connected(
        dialed,
        ip(dialed.0),
        Direction::Outbound,
        OUR_NONCE,
        NOW + 1,
    );
    assert_eq!(asked_on_tick(&mut node, NOW + 2), vec![(new, hashes[0])]);
}

#[test]
fn a_reply_that_extends_nothing_is_asked_for_again_only_after_the_interval() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Nothing);
    assert_eq!(actions, vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    let before_the_interval = NOW + PROVEN_RANGES_ASK_INTERVAL_SECS - 1;
    assert_eq!(asked_on_tick(&mut node, before_the_interval), vec![]);
    assert_eq!(
        asked_on_tick(&mut node, before_the_interval + 1),
        vec![(FIRST_PEER, hashes[0])]
    );
}

#[test]
fn a_node_asks_nobody_without_a_verifier() {
    let (mut node, _, _) = node_on_blocks_with_transactions();
    node.proof_verifier = None;
    assert_eq!(asked_on_tick(&mut node, NOW), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
}

#[test]
fn a_peer_that_does_not_answer_holds_the_node_back_for_the_timeout_and_another_is_asked() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let second_peer = pool_peer(&mut node, 2);
    // The lowest ID first among peers never asked.
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let before_the_deadline = NOW + PROOF_REQUEST_TIMEOUT_SECS - 1;
    assert_eq!(asked_on_tick(&mut node, before_the_deadline), vec![]);
    // At the deadline the request is given up, with no penalty, and the other peer is asked.
    node.tick(before_the_deadline + 1);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(second_peer, hashes[0])]
    );
    // The first peer's answer comes too late: the node no longer waits for it.
    let late = listing(&hashes, &[(1, &[SIGNED])], digest(&[&txs[0]]));
    let actions = replied(
        &mut node,
        FIRST_PEER,
        ProvenRangesReply::Ranges(late.clone()),
    );
    assert_eq!(actions, vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    // The second peer's is the one asked for.
    replied(&mut node, second_peer, ProvenRangesReply::Ranges(late));
    assert_eq!(node.proven_head().end, hashes[1]);
}

#[test]
fn a_request_to_a_peer_that_left_is_forgotten() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    let second_peer = pool_peer(&mut node, 2);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    node.peer_disconnected(FIRST_PEER, NOW);
    node.drain_actions();
    // No deadline to wait for: the next tick asks the peer that is left.
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1),
        vec![(second_peer, hashes[0])]
    );
}

#[test]
fn a_listing_that_is_wrong_for_anyone_disconnects_its_sender_and_one_the_node_cannot_take_does_not()
{
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let second_peer = pool_peer(&mut node, 2);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    // A range that ends at a block the node does not hold: the peer may be ahead of it.
    let mut ahead = hashes.clone();
    ahead[3] = BlockHash::from([9; 32]);
    let beyond = listing(&ahead, &[(3, &[SIGNED; 3])], digest(&[&txs[0]]));
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(beyond));
    assert_eq!(actions, vec![]);
    assert_eq!(node.num_peers(), 2);

    // The other peer is asked next, and answers with a proof of other entries.
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1),
        vec![(second_peer, hashes[0])]
    );
    let false_proof = listing(&hashes, &[(1, &[SIGNED])], digest(&[&txs[1]]));
    let actions = replied(
        &mut node,
        second_peer,
        ProvenRangesReply::Ranges(false_proof),
    );
    assert_eq!(
        disconnects(&actions),
        vec![(
            second_peer,
            DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::ProofRejected)
        )]
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.storage.chain_proof(), None);
}

#[test]
fn test_a_record_of_other_keys_than_its_block_lists_disconnects_its_sender() {
    // The header commits to the keys that signed each transaction: a record that names
    // others is not the block's, whatever copy its sender holds.
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let other_key = AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(0b10).unwrap(),
        custody_keys: KeyBits::NONE,
    };
    // Refused before the proof: its output is never read.
    let by_other_keys = listing(
        &hashes,
        &[(3, &[SIGNED, other_key, SIGNED])],
        digest(&[&txs[0], &txs[1], &txs[2]]),
    );
    let not_the_listed_keys = ExtendProvenChainError::NotTheListedKeys {
        tx_hash: txs[1].tx_hash(TEST_NETWORK),
        signer_keys: FIRST_KEY_SIGNED,
    };
    assert_eq!(
        node.derive_extension(hashes[0], &by_other_keys).err(),
        Some(not_the_listed_keys)
    );
    let actions = replied(
        &mut node,
        FIRST_PEER,
        ProvenRangesReply::Ranges(by_other_keys),
    );
    assert_eq!(
        disconnects(&actions),
        vec![(
            FIRST_PEER,
            DisconnectReason::InvalidProvenRanges(not_the_listed_keys)
        )]
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.storage.chain_proof(), None);
}

#[test]
fn test_replacing_signatures_keeps_the_copy_listed_under_other_keys() {
    let account_body = body(5, 0, 1, 2, 10);
    let tx_hash = account_body.tx_hash(TEST_NETWORK);
    let by_first_key = signed_by(5, account_body.clone());
    let by_second_key = signed_by(6, account_body);
    // Two forks include the same body under different keys. The second block
    // stays on a side branch until its child arrives.
    let mut node = two_key_node(config_with_a_two_key_account());
    node.set_proof_verifier(Box::new(HashingVerifier));
    node.config.replace_proven_signatures = true;
    let peer = pool_peer(&mut node, 3);
    deliver(&mut node, peer, &by_first_key);
    let genesis = node.head().hash;
    let first = block_on(genesis, &[&by_first_key], 1);
    announce(&mut node, peer, &first);
    assert_eq!(node.head().hash, first.hash());
    let block = block_on(genesis, &[&by_second_key], 2);
    announce(&mut node, peer, &block);
    node.handle_message(peer, txs_reply(&[&by_second_key]), NOW);
    node.drain_actions();
    assert_eq!(node.head().hash, first.hash());
    assert!(node.storage.header(block.hash()).is_some());
    let child_tx = transaction(2, 0, 1, 5, 10);
    deliver(&mut node, peer, &child_tx);
    let child = block_on(block.hash(), &[&child_tx], 3);
    announce(&mut node, peer, &child);
    assert_eq!(node.head().hash, child.hash());
    let first_entry = TxListEntry::of_transaction(&by_first_key, TEST_NETWORK);
    let second_entry = TxListEntry::of_transaction(&by_second_key, TEST_NETWORK);
    assert_eq!(
        node.storage.listed_tx(&first_entry),
        Some(by_first_key.clone())
    );
    assert_eq!(
        node.storage.listed_tx(&second_entry),
        Some(by_second_key.clone())
    );
    let hashes = vec![genesis, block.hash(), child.hash()];
    let second_key_signed = SignerKeys {
        owner_keys: KeyBits::from_bits(0b10).unwrap(),
        custody_keys: KeyBits::NONE,
    };
    let digest_of_key = |seed: u8| {
        HashingVerifier
            .range_digest(&[test_entry(tx_hash, key_hash(seed))])
            .expect("an entry")
    };

    // The first fork's record does not match this block's keys.
    assert_eq!(
        node.extend_proven_chain(
            genesis,
            &listing(&hashes, &[(1, &[SIGNED])], digest_of_key(5))
        ),
        Err(ExtendProvenChainError::NotTheListedKeys {
            tx_hash,
            signer_keys: second_key_signed,
        })
    );
    // The record of the keys the block lists, with a proof of their entry, extends the
    // proven chain.
    let listed_keys = AuthorizationRecord::Covered {
        owner_keys: second_key_signed.owner_keys,
        custody_keys: KeyBits::NONE,
    };
    assert_eq!(
        node.extend_proven_chain(
            genesis,
            &listing(&hashes, &[(1, &[listed_keys])], digest_of_key(6))
        ),
        Ok(())
    );
    assert_eq!(node.proven_head().end, hashes[1]);
    // Only the second entry is covered. A hash-only request still finds the first.
    node.replace_signatures(1);
    assert_eq!(node.storage.proven_by(&second_entry), Some(genesis));
    assert_eq!(node.storage.listed_tx(&second_entry), None);
    assert_eq!(node.storage.tx_body(tx_hash), Some(by_second_key.body));
    assert_eq!(node.storage.proven_by(&first_entry), None);
    assert_eq!(
        node.storage.listed_tx(&first_entry),
        Some(by_first_key.clone())
    );
    assert_eq!(node.storage.tx(tx_hash), Some(by_first_key));

    // If a fresh range leaves the second entry uncovered, the first cannot supply it.
    node.rewind_proven_chain_to_last_checkpoint();
    let records = [AuthorizationRecord::NotCovered, SIGNED];
    let range_listing = listing(&hashes, &[(2, &records)], digest(&[&child_tx]));
    assert_eq!(
        node.extend_proven_chain(genesis, &range_listing),
        Err(ExtendProvenChainError::NotCoveredWithoutSignature { tx_hash })
    );
}

#[test]
fn the_errors_that_are_the_listing_s_fault_are_those_no_state_of_the_node_explains() {
    let tx_hash = transaction(1, 0, 1, 2, 10).tx_hash(TEST_NETWORK);
    let block = BlockHash::from([9; 32]);
    let the_listing_s = [
        ExtendProvenChainError::WrongFormat { found: 0 },
        ExtendProvenChainError::RecordCount { index: 0 },
        ExtendProvenChainError::NotTheListedKeys {
            tx_hash,
            signer_keys: FIRST_KEY_SIGNED,
        },
        ExtendProvenChainError::EmptyRange { index: 0 },
        ExtendProvenChainError::UnprovenScheme { index: 0 },
        ExtendProvenChainError::TooManyEntries {
            num_entries: CHECKPOINT_ENTRIES + 1,
        },
        ExtendProvenChainError::ProofRejected,
        ExtendProvenChainError::NotTheDigestSent { index: 0 },
    ];
    let the_node_s = [
        ExtendProvenChainError::NoVerifier,
        ExtendProvenChainError::NotAtProvenEnd { proven_end: block },
        ExtendProvenChainError::ProvenEndNotOnChain { proven_end: block },
        ExtendProvenChainError::RangeNotOnChain { index: 0 },
        ExtendProvenChainError::NotCoveredWithoutSignature { tx_hash },
    ];
    for error in the_listing_s {
        assert!(error.is_the_listing_s_fault(), "{error:?}");
    }
    for error in the_node_s {
        assert!(!error.is_the_listing_s_fault(), "{error:?}");
    }
}

#[test]
fn a_node_that_asks_a_node_that_lists_ends_with_the_same_proven_chain() {
    // Two nodes on the same chain: one was given the proven chain by a prover, in two
    // steps, and the other asks it.
    let (mut lister, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    let at_6 = fold(fold(at_3, digests[2]), digests[3]);
    let first = listing(&hashes, &[(1, &[SIGNED]), (3, &[SIGNED; 2])], at_3);
    assert_eq!(lister.extend_proven_chain(hashes[0], &first), Ok(()));
    let second = listing(&hashes, &[(4, &[SIGNED]), (6, &[SIGNED])], at_6);
    assert_eq!(lister.extend_proven_chain(hashes[3], &second), Ok(()));

    let (mut asker, asker_hashes, _) = node_on_blocks_with_transactions();
    assert_eq!(asker_hashes, hashes);
    asker.tick(NOW);
    let mut to_lister = messages_to(&asker.drain_actions(), FIRST_PEER);
    let mut num_requests = 0;
    while let Some(request) = to_lister.pop() {
        assert!(
            matches!(request, Message::GetProvenRanges(_)),
            "{request:?}"
        );
        num_requests += 1;
        lister.handle_message(FIRST_PEER, request, NOW);
        let replies = messages_to(&lister.drain_actions(), FIRST_PEER);
        assert_eq!(replies.len(), 1);
        for reply in replies {
            asker.handle_message(FIRST_PEER, reply, NOW);
        }
        let actions = actions_with_proofs_checked(&mut asker);
        assert_eq!(disconnects(&actions), vec![]);
        to_lister = messages_to(&actions, FIRST_PEER);
    }
    // The lister holds no checkpoint, so its one listing is its whole proven chain.
    assert_eq!(num_requests, 1);
    assert_eq!(asker.proven_head(), lister.proven_head());
    assert_eq!(asker.storage.chain_proof(), lister.storage.chain_proof());
    for after_height in [0, 1, 3, 4] {
        assert_eq!(
            stored_range(&asker, &hashes, after_height),
            stored_range(&lister, &hashes, after_height)
        );
    }
    for block_hash in &hashes[1..] {
        assert_eq!(
            asker.storage.block_records(*block_hash),
            lister.storage.block_records(*block_hash)
        );
    }
}

#[test]
fn a_peer_that_owes_an_answer_is_not_asked_again_and_its_late_answer_is_no_fault() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    // The deadline passes. The peer, the only one, is not asked again, however long it takes:
    // a reply names no request, so a second one could be answered by the first one's listing.
    let after_the_deadline = NOW + PROOF_REQUEST_TIMEOUT_SECS;
    assert_eq!(asked_on_tick(&mut node, after_the_deadline), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
    // Meanwhile the proven chain moves on, here by a prover's listing.
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, digests[0]);

    // The late answer was made for the request from genesis. Checked from where the proven
    // chain ends now it would not hold; it is not checked at all, and costs the peer nothing.
    let late = listing(&hashes, &[(1, &[SIGNED])], digests[0]);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(late));
    assert_eq!(actions, vec![]);
    assert_eq!(node.num_peers(), 1);
    assert_eq!(node.proven_head().end, hashes[1]);
    // The peer has answered: it is asked again, from the new end.
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1_001),
        vec![(FIRST_PEER, hashes[1])]
    );

    // It lets that request pass its deadline too, and then reconnects: what it owed went with
    // the connection, and it is asked again.
    assert_eq!(asked_on_tick(&mut node, NOW + 2_000), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 3_000), vec![]);
    node.peer_disconnected(FIRST_PEER, NOW + 3_000);
    pool_peer(&mut node, FIRST_PEER.0);
    assert_eq!(
        asked_on_tick(&mut node, NOW + 3_001),
        vec![(FIRST_PEER, hashes[1])]
    );
}

#[test]
fn a_peer_that_reconnects_is_not_asked_sooner_than_one_that_stayed() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    let second_peer = pool_peer(&mut node, 2);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    replied(&mut node, FIRST_PEER, ProvenRangesReply::Nothing);
    // The first peer leaves and comes back from the same address: to the node it is a peer
    // that was never asked. The second peer is asked next all the same, and the first not
    // before the interval since its address was asked has passed.
    node.peer_disconnected(FIRST_PEER, NOW);
    pool_peer(&mut node, FIRST_PEER.0);
    node.drain_actions();
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1),
        vec![(second_peer, hashes[0])]
    );
    replied(&mut node, second_peer, ProvenRangesReply::Nothing);
    let before_the_interval = NOW + PROVEN_RANGES_ASK_INTERVAL_SECS - 1;
    assert_eq!(asked_on_tick(&mut node, before_the_interval), vec![]);
    assert_eq!(
        asked_on_tick(&mut node, before_the_interval + 1),
        vec![(FIRST_PEER, hashes[0])]
    );
}

#[test]
fn the_peer_whose_listing_extended_the_proven_chain_is_asked_again_before_any_other() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let third_peer = pool_peer(&mut node, 3);
    // The first peer lists nothing, so the third is asked.
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    replied(&mut node, FIRST_PEER, ProvenRangesReply::Nothing);
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1),
        vec![(third_peer, hashes[0])]
    );
    // A peer that was never asked connects, with an ID below the third's.
    pool_peer(&mut node, 2);
    // The third peer's listing extends the proven chain: the next request is its own.
    let listed = listing(&hashes, &[(1, &[SIGNED])], digest(&[&txs[0]]));
    let actions = replied(&mut node, third_peer, ProvenRangesReply::Ranges(listed));
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(third_peer, hashes[1])]
    );
}

#[test]
fn a_node_that_is_not_synced_asks_nobody() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    // A peer that claims more work than the node holds: the node syncs from it, and until
    // that sync ends it asks no peer for proven ranges.
    let actions = connect_with_work(&mut node, 2, true, Work::from(1_000));
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    assert!(!node.is_synced());
    assert_eq!(asked_on_tick(&mut node, NOW), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 1), vec![]);
    // The peer leaves, and with it the sync: the node asks the peer that is left.
    node.peer_disconnected(PeerId(2), NOW + 1);
    node.drain_actions();
    assert!(node.is_synced());
    assert_eq!(
        asked_on_tick(&mut node, NOW + 2),
        vec![(FIRST_PEER, hashes[0])]
    );
}

// The verdict of a listing's proof comes after the listing.

/// The node's actions on a `ProvenRanges` reply from `peer`, the proof it asks to have
/// verified left unchecked.
fn replied_unchecked(node: &mut TestNode, peer: PeerId, reply: ProvenRangesReply) -> Vec<Action> {
    node.handle_message(peer, Message::ProvenRanges(reply), NOW);
    node.drain_actions()
}

/// A node that asked its first peer for proven ranges and was sent the listing of blocks 1
/// to 3, whose proof it waits for the verdict of, with the name of that check; the hashes
/// by height, and the digests of [`four_digests`].
fn node_awaiting_the_verdict_of_a_peer_s_listing()
-> (TestNode, Vec<BlockHash>, [ProofOutput; 4], ProofCheckId) {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let listed = listing(
        &hashes,
        &[(1, &[SIGNED]), (3, &[SIGNED; 2])],
        fold(digests[0], digests[1]),
    );
    let actions = replied_unchecked(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(listed));
    let [check] = proof_checks(&actions)[..] else {
        panic!("one proof to verify, got {actions:?}");
    };
    (node, hashes, digests, check)
}

#[test]
fn a_peer_s_listing_is_written_once_its_proof_is_verified_and_nothing_is_asked_meanwhile() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let listed = listing(&hashes, &[(1, &[SIGNED]), (3, &[SIGNED; 2])], at_3);
    let reply = ProvenRangesReply::Ranges(listed.clone());

    // The node asks for the proof to be verified with the output it derived, and that is all.
    let check = ProofCheckId(0);
    assert_eq!(
        replied_unchecked(&mut node, FIRST_PEER, reply.clone()),
        vec![Action::VerifyProof {
            check,
            proof: listed.proof().clone(),
            output: at_3,
        }]
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.storage.chain_proof(), None);
    // While it waits it asks nobody, however long: the verdict is no peer's to give. And a
    // second listing is one it did not ask for.
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
    assert_eq!(replied_unchecked(&mut node, FIRST_PEER, reply), vec![]);

    assert_eq!(node.proof_verified(check, true, NOW + 1_000), None);
    assert_eq!(node.proven_head().end, hashes[3]);
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.output),
        Some(at_3)
    );
    // The peer whose listing it was is asked for the next.
    assert_eq!(
        node.drain_actions(),
        vec![Action::Send {
            peer: FIRST_PEER,
            message: Message::GetProvenRanges(hashes[3]),
        }]
    );
}

#[test]
fn the_verdict_of_a_listing_whose_peer_left_writes_it_if_it_verifies_and_disconnects_nobody() {
    for verifies in [true, false] {
        let (mut node, hashes, _, check) = node_awaiting_the_verdict_of_a_peer_s_listing();
        node.peer_disconnected(FIRST_PEER, NOW);
        assert_eq!(node.drain_actions(), vec![]);
        assert_eq!(node.proof_verified(check, verifies, NOW), None);
        // Nobody to disconnect, and nobody to ask for the next ranges.
        assert_eq!(node.drain_actions(), vec![], "verifies: {verifies}");
        let proven_end = if verifies { hashes[3] } else { hashes[0] };
        assert_eq!(node.proven_head().end, proven_end, "verifies: {verifies}");
    }
}

#[test]
fn a_listing_the_chain_moved_under_while_its_proof_was_verified_is_not_written_at_no_cost() {
    // A reorg takes block 3, which the listing ends at, off the current chain.
    let (mut node, hashes, _, check) = node_awaiting_the_verdict_of_a_peer_s_listing();
    reorg_to_a_branch_on(&mut node, hashes[2], &[], 5);
    node.drain_actions();
    assert_eq!(node.proof_verified(check, true, NOW), None);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(stored_range(&node, &hashes, 0), None);
    assert_eq!(node.storage.chain_proof(), None);

    // A prover's listing extends the proven chain first: the peer's was folded onto the
    // chain as it was before.
    let (mut node, hashes, digests, check) = node_awaiting_the_verdict_of_a_peer_s_listing();
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, digests[0]);
    assert_eq!(node.proof_verified(check, true, NOW), None);
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.proven_head().end, hashes[1]);
    assert_eq!(
        node.storage.chain_proof().map(|proof| proof.output),
        Some(digests[0])
    );
}

#[test]
fn a_caller_s_listing_gets_its_result_with_the_verdict() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let at_1 = digests[0];
    let over_1 = listing(&hashes, &[(1, &[SIGNED])], at_1);
    // A listing that fails before its proof is looked at asks for nothing.
    assert_eq!(
        node.begin_extend_proven_chain(hashes[1], &over_1),
        Err(ExtendProvenChainError::NotAtProvenEnd {
            proven_end: hashes[0]
        })
    );
    assert_eq!(node.drain_actions(), vec![]);

    // Three times the same listing: a caller may give a listing before the last one's
    // verdict.
    let checks: Vec<ProofCheckId> = (0..3)
        .map(|_| node.begin_extend_proven_chain(hashes[0], &over_1).unwrap())
        .collect();
    assert_eq!(proof_checks(&node.drain_actions()), checks);
    assert_eq!(
        node.proof_verified(checks[0], false, NOW),
        Some(Err(ExtendProvenChainError::ProofRejected))
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.proof_verified(checks[1], true, NOW), Some(Ok(())));
    assert_eq!(node.proven_head().end, hashes[1]);
    // The third was folded onto the proven chain as it was before the second was written.
    assert_eq!(
        node.proof_verified(checks[2], true, NOW),
        Some(Err(ExtendProvenChainError::NotAtProvenEnd {
            proven_end: hashes[1]
        }))
    );

    // A reorg above the proven chain's end leaves that chain as it is, and takes the block
    // the next listing ends at.
    let over_3 = listing(&hashes, &[(3, &[SIGNED; 2])], fold(at_1, digests[1]));
    let check = node.begin_extend_proven_chain(hashes[1], &over_3).unwrap();
    reorg_to_a_branch_on(&mut node, hashes[2], &[], 5);
    assert_eq!(
        node.proof_verified(check, true, NOW),
        Some(Err(ExtendProvenChainError::RangeNotOnChain { index: 0 }))
    );
    assert_eq!(node.proven_head().end, hashes[1]);
    assert_eq!(stored_range(&node, &hashes, 1), None);
    assert_eq!(disconnects(&node.drain_actions()), vec![]);
}

#[test]
#[should_panic(expected = "a verdict names a check the node asked for and was not told of yet")]
fn a_verdict_the_node_does_not_wait_for_is_a_broken_invariant() {
    let (mut node, _, _, check) = node_awaiting_the_verdict_of_a_peer_s_listing();
    assert_eq!(node.proof_verified(check, true, NOW), None);
    node.proof_verified(check, true, NOW);
}

// A proof that ends past the proven chain.

/// `ranges` as a peer sends them without a proof, each the height it ends at with its records.
fn without_proof(
    hashes: &[BlockHash],
    ranges: &[(u64, &[AuthorizationRecord])],
) -> ProvenRangesReply {
    ProvenRangesReply::WithoutProof(
        ListedRanges::new(listed_ranges(hashes, ranges)).expect("ranges"),
    )
}

/// `digests` as a peer sends them, with the proof the hashing verifier accepts for `output`.
fn digests_under(digests: &[ProofOutput], output: ProofOutput) -> RangeDigestsReply {
    RangeDigestsReply::Digests(
        DigestListing::new(digests.to_vec(), FORMAT, proof_of(output)).expect("digests"),
    )
}

fn range_digests_requests(actions: &[Action]) -> Vec<(PeerId, BlockHash)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Send {
                peer,
                message: Message::GetRangeDigests(after),
            } => Some((*peer, *after)),
            _ => None,
        })
        .collect()
}

/// The node's actions on a `RangeDigests` reply from `peer`, the proof it asks to have
/// verified checked at once ([`actions_with_proofs_checked`]).
fn replied_with_digests(
    node: &mut TestNode,
    peer: PeerId,
    reply: RangeDigestsReply,
) -> Vec<Action> {
    node.handle_message(peer, Message::RangeDigests(reply), NOW);
    actions_with_proofs_checked(node)
}

/// The outputs of the chain proofs that end at heights 1, 3, 4 and 6 on the chain of
/// [`node_on_blocks_with_transactions`], over the ranges of [`four_digests`].
fn four_outputs(digests: &[ProofOutput; 4]) -> [ProofOutput; 4] {
    let at_1 = digests[0];
    let at_3 = fold(at_1, digests[1]);
    let at_4 = fold(at_3, digests[2]);
    [at_1, at_3, at_4, fold(at_4, digests[3])]
}

/// A node whose first peer sent it ranges without a proof and then the digests of its four
/// ranges with the proof that ends at height 6, which verified: the node holds that proof
/// ahead, and has asked the peer for its ranges again. Returns the hashes by height, the
/// digests and the outputs of [`four_outputs`].
fn node_with_a_proof_ahead() -> (TestNode, Vec<BlockHash>, [ProofOutput; 4], [ProofOutput; 4]) {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let outputs = four_outputs(&digests);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    assert_eq!(
        range_digests_requests(&actions),
        vec![(FIRST_PEER, hashes[0])]
    );
    let actions = replied_with_digests(&mut node, FIRST_PEER, digests_under(&digests, outputs[3]));
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(FIRST_PEER, hashes[0])]
    );
    (node, hashes, digests, outputs)
}

#[test]
fn ranges_sent_without_a_proof_wait_for_the_digests_and_are_written_under_the_proof_those_verify() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let [_, _, _, at_6] = four_outputs(&digests);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);

    // No proof covers the ranges: nothing is written, and the node asks the peer for the
    // digests of its ranges up to its next proof.
    node.handle_message(
        FIRST_PEER,
        Message::ProvenRanges(without_proof(&hashes, &[(1, &[SIGNED])])),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(proof_checks(&actions), vec![]);
    assert_eq!(
        range_digests_requests(&actions),
        vec![(FIRST_PEER, hashes[0])]
    );
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(stored_range(&node, &hashes, 0), None);

    // The digests fold to the output the proof verifies with: still nothing is written, and
    // the node asks for the ranges again.
    let actions = replied_with_digests(&mut node, FIRST_PEER, digests_under(&digests, at_6));
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(FIRST_PEER, hashes[0])]
    );
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);

    // The ranges of a reply are written at once, each being the range of its digest, and no
    // proof is verified for them. The proven chain then ends where the node holds no chain
    // proof, under the one it verified.
    node.handle_message(
        FIRST_PEER,
        Message::ProvenRanges(without_proof(&hashes, &[(1, &[SIGNED]), (3, &[SIGNED; 2])])),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(proof_checks(&actions), vec![]);
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[3],
            end_height: Height(3),
            since_checkpoint: IntervalSize {
                num_ranges: 2,
                num_records: 3,
                num_entries: 3,
            },
        }
    );
    assert_eq!(
        stored_range(&node, &hashes, 0).map(|range| (range.last, range.digest)),
        Some((hashes[1], digests[0]))
    );
    assert_eq!(
        stored_range(&node, &hashes, 1).map(|range| (range.last, range.digest)),
        Some((hashes[3], digests[1]))
    );
    assert_eq!(node.storage.block_records(hashes[3]), Some(vec![SIGNED; 2]));
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(node.storage.checkpoint_heights(), vec![]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(FIRST_PEER, hashes[3])]
    );

    // The last ranges before the peer's proof come with it, as the rest of an interval does.
    // They are written under the proof the node verified, which then ends its proven chain.
    let rest = listing(&hashes, &[(4, &[SIGNED]), (6, &[SIGNED])], at_6);
    node.handle_message(
        FIRST_PEER,
        Message::ProvenRanges(ProvenRangesReply::Ranges(rest)),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(proof_checks(&actions), vec![]);
    assert_eq!(disconnects(&actions), vec![]);
    let chain_proof = ChainProof {
        format: FORMAT,
        last: hashes[6],
        last_height: Height(6),
        output: at_6,
        proof: proof_of(at_6),
    };
    assert_eq!(node.storage.chain_proof(), Some(chain_proof.clone()));
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Held(chain_proof));
    assert_eq!(
        node.proven_head(),
        ProvenHead {
            end: hashes[6],
            end_height: Height(6),
            since_checkpoint: IntervalSize {
                num_ranges: 4,
                num_records: 5,
                num_entries: 5,
            },
        }
    );
    assert_eq!(node.storage.checkpoint_heights(), vec![]);
    // Its proven chain ends at its head: nothing to ask for, now or later.
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
}

#[test]
fn the_chain_proof_a_proof_ahead_starts_from_is_kept_as_a_checkpoint_which_a_restart_goes_on_from()
{
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let [at_1, _, _, at_6] = four_outputs(&digests);
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[1])]);
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(3, &[SIGNED; 2])]),
    );
    // The digests of the ranges after the proven chain's end fold onto its output.
    let actions = replied_with_digests(&mut node, FIRST_PEER, digests_under(&digests[1..], at_6));
    assert_eq!(disconnects(&actions), vec![]);
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(3, &[SIGNED; 2])]),
    );

    // The chain proof at height 1 is the last proof the node holds until its proven chain
    // reaches the proof ahead: it stays, as a checkpoint, though its interval is far from
    // full.
    let after_one_step = ProvenHead {
        end: hashes[3],
        end_height: Height(3),
        since_checkpoint: IntervalSize {
            num_ranges: 1,
            num_records: 2,
            num_entries: 2,
        },
    };
    assert_eq!(node.proven_head(), after_one_step);
    assert_eq!(node.storage.checkpoint_heights(), vec![Height(1)]);
    assert_eq!(
        node.storage.checkpoint(Height(1)).map(|proof| proof.output),
        Some(at_1)
    );
    assert_eq!(node.storage.chain_proof(), None);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);

    // The proof ahead is kept in memory alone. A node that restarts holds the ranges it
    // wrote and no proof at their end, and takes a listing from there: the output there is
    // the checkpoint's with the digest of the range folded on.
    let mut restarted: TestNode =
        Node::new(node.config().clone(), node.into_storage(), rules(), NOW).unwrap();
    restarted.set_proof_verifier(Box::new(HashingVerifier));
    assert_eq!(restarted.proven_head(), after_one_step);
    assert_eq!(restarted.proven_end_proof(), ProvenEndProof::NotHeld);
    let rest = listing(&hashes, &[(4, &[SIGNED]), (6, &[SIGNED])], at_6);
    assert_eq!(restarted.extend_proven_chain(hashes[3], &rest), Ok(()));
    assert_eq!(
        restarted.storage.chain_proof().map(|proof| proof.output),
        Some(at_6)
    );
    assert_eq!(restarted.storage.checkpoint_heights(), vec![Height(1)]);
}

/// Ranges as a peer lists them, each the height it ends at with its records.
type RangeEnds<'a> = &'a [(u64, &'a [AuthorizationRecord])];

#[test]
fn a_range_that_is_not_the_one_its_digest_names_disconnects_the_peer_and_nothing_is_written() {
    // The first range of the reply, and the second: one range where the digests name two.
    let cases: [(RangeEnds<'_>, usize); 2] = [
        (&[(3, &[SIGNED; 3])], 0),
        (&[(1, &[SIGNED]), (4, &[SIGNED; 3])], 1),
    ];
    for (ranges, index) in cases {
        let (mut node, hashes, _, _) = node_with_a_proof_ahead();
        let actions = replied(&mut node, FIRST_PEER, without_proof(&hashes, ranges));
        assert_eq!(
            disconnects(&actions),
            vec![(
                FIRST_PEER,
                DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::NotTheDigestSent {
                    index
                })
            )],
            "index {index}"
        );
        assert_eq!(node.proven_head().end, hashes[0], "index {index}");
        assert_eq!(stored_range(&node, &hashes, 0), None, "index {index}");
        assert_eq!(node.storage.block_records(hashes[1]), None, "index {index}");
    }
}

/// The digests a peer sends, given those of the four ranges and the output of the chain proof
/// that ends at the last of them.
type DigestsSent = fn(&[ProofOutput; 4], ProofOutput) -> DigestListing;

#[test]
fn digests_whose_proof_does_not_verify_or_is_of_another_format_disconnect_their_sender() {
    let cases: [(&str, DigestsSent, ExtendProvenChainError); 3] = [
        (
            "a proof of other ranges",
            |digests, _| {
                DigestListing::new(digests.to_vec(), FORMAT, proof_of(digests[0])).unwrap()
            },
            ExtendProvenChainError::ProofRejected,
        ),
        (
            "a digest that is not a range's",
            |digests, at_6| {
                let mut digests = digests.to_vec();
                digests[2] = ProofOutput([7; 32]);
                DigestListing::new(digests, FORMAT, proof_of(at_6)).unwrap()
            },
            ExtendProvenChainError::ProofRejected,
        ),
        (
            "another format",
            |digests, at_6| {
                DigestListing::new(digests.to_vec(), FORMAT - 1, proof_of(at_6)).unwrap()
            },
            ExtendProvenChainError::WrongFormat { found: FORMAT - 1 },
        ),
    ];
    for (name, digest_listing, error) in cases {
        let (mut node, hashes, txs) = node_on_blocks_with_transactions();
        let digests = four_digests(&txs);
        let [_, _, _, at_6] = four_outputs(&digests);
        assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
        replied(
            &mut node,
            FIRST_PEER,
            without_proof(&hashes, &[(1, &[SIGNED])]),
        );
        let actions = replied_with_digests(
            &mut node,
            FIRST_PEER,
            RangeDigestsReply::Digests(digest_listing(&digests, at_6)),
        );
        assert_eq!(
            disconnects(&actions),
            vec![(FIRST_PEER, DisconnectReason::InvalidProvenRanges(error))],
            "{name}"
        );
        assert_eq!(proven_ranges_requests(&actions), vec![], "{name}");
        assert_eq!(node.proven_head().end, hashes[0], "{name}");
        assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld, "{name}");
    }
}

#[test]
fn range_digests_the_node_does_not_wait_for_are_ignored() {
    // With no request out, and with one out for the ranges: no proof is verified, and the
    // request for the ranges still waits for its own reply. Each case has its own node: a
    // third unasked reply on one connection would disconnect it.
    for ask_for_ranges_first in [false, true] {
        let (mut node, hashes, txs) = node_on_blocks_with_transactions();
        let digests = four_digests(&txs);
        let [_, _, _, at_6] = four_outputs(&digests);
        if ask_for_ranges_first {
            assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
        }
        node.handle_message(
            FIRST_PEER,
            Message::RangeDigests(digests_under(&digests, at_6)),
            NOW,
        );
        assert_eq!(node.drain_actions(), vec![]);
        node.handle_message(
            FIRST_PEER,
            Message::RangeDigests(RangeDigestsReply::Nothing),
            NOW,
        );
        assert_eq!(node.drain_actions(), vec![]);
        if ask_for_ranges_first {
            let [at_1, ..] = four_outputs(&digests);
            let first = listing(&hashes, &[(1, &[SIGNED])], at_1);
            replied(&mut node, FIRST_PEER, ProvenRangesReply::Ranges(first));
            assert_eq!(node.proven_head().end, hashes[1]);
        }
    }
}

#[test]
fn a_peer_that_gives_no_digests_is_asked_again_only_after_the_interval() {
    let (mut node, hashes, _) = node_on_blocks_with_transactions();
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    // More ranges lie before its next proof than a reply has digests: no fault of its own.
    let actions = replied_with_digests(&mut node, FIRST_PEER, RangeDigestsReply::Nothing);
    assert_eq!(actions, vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    let before_the_interval = NOW + PROVEN_RANGES_ASK_INTERVAL_SECS - 1;
    assert_eq!(asked_on_tick(&mut node, before_the_interval), vec![]);
    assert_eq!(
        asked_on_tick(&mut node, before_the_interval + 1),
        vec![(FIRST_PEER, hashes[0])]
    );
}

#[test]
fn the_digests_have_the_time_of_a_bulk_reply_to_come_and_then_another_peer_is_asked() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let [_, _, _, at_6] = four_outputs(&digests);
    let second_peer = pool_peer(&mut node, 2);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    assert_eq!(
        range_digests_requests(&actions),
        vec![(FIRST_PEER, hashes[0])]
    );
    // Well past the time a listing has: the node waits for the digests, and asks nobody.
    node.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS - 1);
    assert_eq!(node.drain_actions(), vec![]);
    // At the deadline the request is given up, with no penalty, and the other peer is asked
    // for its ranges.
    node.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    let actions = node.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(second_peer, hashes[0])]
    );
    // The digests come too late: the node no longer waits for them.
    node.handle_message(
        FIRST_PEER,
        Message::RangeDigests(digests_under(&digests, at_6)),
        NOW + INTERVAL_REPLY_TIMEOUT_SECS,
    );
    assert_eq!(node.drain_actions(), vec![]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
}

#[test]
fn a_proof_ahead_goes_with_its_peer_and_another_peer_s_ranges_wait_for_its_own_digests() {
    let (mut node, hashes, _, _) = node_with_a_proof_ahead();
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    assert_eq!(node.proven_head().end, hashes[1]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);

    // The ranges under the proof were that peer's to give: with it gone, the node holds the
    // range it wrote and waits for no proof at its end.
    node.peer_disconnected(FIRST_PEER, NOW);
    node.drain_actions();
    assert_eq!(node.proven_head().end, hashes[1]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);

    // Another peer is asked from there, and its ranges without a proof are not written: the
    // node asks it for its digests.
    let second_peer = pool_peer(&mut node, 2);
    assert_eq!(
        asked_on_tick(&mut node, NOW + 1),
        vec![(second_peer, hashes[1])]
    );
    let actions = replied(
        &mut node,
        second_peer,
        without_proof(&hashes, &[(3, &[SIGNED; 2])]),
    );
    assert_eq!(
        range_digests_requests(&actions),
        vec![(second_peer, hashes[1])]
    );
    assert_eq!(node.proven_head().end, hashes[1]);
}

/// Has the first peer list the range to height 1 without a proof, and checks that the node
/// takes it under the proof ahead it holds of that peer: it asks for no digests and has no
/// proof verified, and a prover waits for the proof again.
fn assert_first_range_taken_under_the_proof_ahead(node: &mut TestNode, hashes: &[BlockHash]) {
    node.handle_message(
        FIRST_PEER,
        Message::ProvenRanges(without_proof(hashes, &[(1, &[SIGNED])])),
        NOW,
    );
    let actions = node.drain_actions();
    assert_eq!(proof_checks(&actions), vec![]);
    assert_eq!(range_digests_requests(&actions), vec![]);
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_head().end, hashes[1]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);
}

#[test]
fn a_proof_ahead_whose_peer_lists_no_range_the_node_takes_is_kept_and_not_verified_again() {
    // The peer lists nothing: it has none of those ranges to give now, as after a reorg of
    // its own. That costs it nothing, and a prover stops waiting for the proof.
    let (mut node, hashes, _, _) = node_with_a_proof_ahead();
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);
    let actions = replied(&mut node, FIRST_PEER, ProvenRangesReply::Nothing);
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
    // The proof stays: asked again, the peer lists its ranges, which the node takes under it.
    assert_eq!(
        asked_on_tick(&mut node, NOW + PROVEN_RANGES_ASK_INTERVAL_SECS),
        vec![(FIRST_PEER, hashes[0])]
    );
    assert_first_range_taken_under_the_proof_ahead(&mut node, &hashes);

    // The peer lists a range that ends at no block of the node's chain: no fault of the
    // peer's, and no range to take under its proof, which stays too.
    let (mut node, hashes, _, _) = node_with_a_proof_ahead();
    let off_the_chain = ListedRange {
        last: BlockHash::from([0xee; 32]),
        records: vec![SIGNED],
    };
    let actions = replied(
        &mut node,
        FIRST_PEER,
        ProvenRangesReply::WithoutProof(ListedRanges::new(vec![off_the_chain]).expect("ranges")),
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
    assert_eq!(node.proven_head().end, hashes[0]);
    assert_eq!(
        asked_on_tick(&mut node, NOW + PROVEN_RANGES_ASK_INTERVAL_SECS),
        vec![(FIRST_PEER, hashes[0])]
    );
    assert_first_range_taken_under_the_proof_ahead(&mut node, &hashes);
}

#[test]
fn a_proof_ahead_whose_peer_does_not_list_its_ranges_in_time_is_kept_and_not_verified_again() {
    let (mut node, hashes, _, _) = node_with_a_proof_ahead();
    // Just before the deadline of the request the node still waits, under the proof.
    assert_eq!(
        asked_on_tick(&mut node, NOW + PROOF_REQUEST_TIMEOUT_SECS - 1),
        vec![]
    );
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);
    // Past it the peer owes an answer and is not asked again, so it gives no range under
    // the proof: a prover stops waiting for it.
    assert_eq!(
        asked_on_tick(&mut node, NOW + PROOF_REQUEST_TIMEOUT_SECS),
        vec![]
    );
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
    // The late answer is to a request the node gave up, and only lets the peer be asked
    // again.
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_head().end, hashes[0]);
    // The proof stayed: the answer to the next request is taken under it.
    assert_eq!(
        asked_on_tick(&mut node, NOW + PROVEN_RANGES_ASK_INTERVAL_SECS),
        vec![(FIRST_PEER, hashes[0])]
    );
    assert_first_range_taken_under_the_proof_ahead(&mut node, &hashes);
}

#[test]
fn a_proof_ahead_goes_when_the_proven_chain_changes_by_another_listing_or_is_taken_back() {
    // A prover's listing extends the proven chain: the digests continued it as it was. The
    // peer's answer to the request under way then waits for its digests from the new end.
    let (mut node, hashes, _, [at_1, _, _, _]) = node_with_a_proof_ahead();
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(3, &[SIGNED; 2])]),
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        range_digests_requests(&actions),
        vec![(FIRST_PEER, hashes[1])]
    );
    assert_eq!(node.proven_head().end, hashes[1]);

    // A prover has the node take its proven chain back: there is no proof to wait for then.
    let (mut node, _, _, _) = node_with_a_proof_ahead();
    assert_eq!(node.proven_end_proof(), ProvenEndProof::Ahead);
    node.rewind_proven_chain_to_last_checkpoint();
    assert_eq!(node.proven_end_proof(), ProvenEndProof::NotHeld);
}

#[test]
fn ranges_listed_past_the_end_of_the_proof_ahead_are_left_for_the_next_proof() {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let [_, at_3, _, _] = four_outputs(&digests);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    // The peer's next proof ends at height 3, two ranges on.
    replied_with_digests(&mut node, FIRST_PEER, digests_under(&digests[..2], at_3));
    // It has dropped that checkpoint since, and lists on toward the one after it. The node
    // takes the two ranges its proof covers, and asks again from their end.
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(
            &hashes,
            &[(1, &[SIGNED]), (3, &[SIGNED; 2]), (4, &[SIGNED])],
        ),
    );
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(node.proven_head().end, hashes[3]);
    assert_eq!(stored_range(&node, &hashes, 3), None);
    assert_eq!(node.storage.block_records(hashes[4]), None);
    assert_eq!(
        node.storage
            .chain_proof()
            .map(|proof| (proof.last, proof.output)),
        Some((hashes[3], at_3))
    );
    assert_eq!(
        proven_ranges_requests(&actions),
        vec![(FIRST_PEER, hashes[3])]
    );
}

/// A node whose first peer sent it ranges without a proof and then the digests of its four
/// ranges, with the name of the check of their proof, whose verdict it waits for.
fn node_awaiting_the_verdict_of_a_proof_ahead()
-> (TestNode, Vec<BlockHash>, [ProofOutput; 4], ProofCheckId) {
    let (mut node, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let outputs = four_outputs(&digests);
    assert_eq!(asked_on_tick(&mut node, NOW), vec![(FIRST_PEER, hashes[0])]);
    replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(1, &[SIGNED])]),
    );
    node.handle_message(
        FIRST_PEER,
        Message::RangeDigests(digests_under(&digests, outputs[3])),
        NOW,
    );
    let actions = node.drain_actions();
    let [check] = proof_checks(&actions)[..] else {
        panic!("one proof to verify, got {actions:?}");
    };
    assert_eq!(proven_ranges_requests(&actions), vec![]);
    (node, hashes, outputs, check)
}

#[test]
fn a_proof_ahead_verified_once_the_proven_chain_moved_or_its_peer_left_is_not_kept() {
    // The proven chain moves while the proof is verified: the digests were folded onto the
    // output it ended with then.
    let (mut node, hashes, [at_1, _, _, _], check) = node_awaiting_the_verdict_of_a_proof_ahead();
    // While the verdict is out the node asks nobody.
    assert_eq!(asked_on_tick(&mut node, NOW + 1_000), vec![]);
    extend_by_one_range(&mut node, &hashes, 0, 1, 1, at_1);
    assert_eq!(node.proof_verified(check, true, NOW), None);
    assert_eq!(node.drain_actions(), vec![]);
    // The peer's next ranges without a proof wait for its digests, as with no proof ahead.
    assert_eq!(
        asked_on_tick(&mut node, NOW + 2_000),
        vec![(FIRST_PEER, hashes[1])]
    );
    let actions = replied(
        &mut node,
        FIRST_PEER,
        without_proof(&hashes, &[(3, &[SIGNED; 2])]),
    );
    assert_eq!(
        range_digests_requests(&actions),
        vec![(FIRST_PEER, hashes[1])]
    );
    assert_eq!(node.proven_head().end, hashes[1]);

    // The peer leaves while the proof is verified: whatever the verdict nobody is
    // disconnected, and no proof ahead is held.
    for verifies in [true, false] {
        let (mut node, _, _, check) = node_awaiting_the_verdict_of_a_proof_ahead();
        node.peer_disconnected(FIRST_PEER, NOW);
        node.drain_actions();
        assert_eq!(node.proof_verified(check, verifies, NOW), None);
        assert_eq!(node.drain_actions(), vec![], "verifies: {verifies}");
        assert_eq!(
            node.proven_end_proof(),
            ProvenEndProof::NotHeld,
            "verifies: {verifies}"
        );
    }
}

#[test]
fn a_node_that_asks_a_node_whose_ranges_pass_one_reply_ends_with_the_same_proven_chain() {
    // The lister holds four ranges under one chain proof, as a node that dropped the
    // checkpoints between them, and each of the first three counts the entries of a whole
    // reply: no two of them fit one, so it sends each without the proof.
    let (mut lister, hashes, txs) = node_on_blocks_with_transactions();
    let digests = four_digests(&txs);
    let [_, _, _, at_6] = four_outputs(&digests);
    let ranges: [(u64, &[AuthorizationRecord]); 4] = [
        (1, &[SIGNED]),
        (3, &[SIGNED; 2]),
        (4, &[SIGNED]),
        (6, &[SIGNED]),
    ];
    let whole = listing(&hashes, &ranges, at_6);
    assert_eq!(lister.extend_proven_chain(hashes[0], &whole), Ok(()));
    for after_height in [0, 1, 3] {
        let range = stored_range(&lister, &hashes, after_height).unwrap();
        lister.storage.write(vec![WriteOp::PutProvenRange {
            range: ProvenRange {
                num_entries: CHECKPOINT_ENTRIES,
                ..range
            },
        }]);
    }

    let (mut asker, asker_hashes, _) = node_on_blocks_with_transactions();
    assert_eq!(asker_hashes, hashes);
    asker.tick(NOW);
    let mut to_lister = messages_to(&asker.drain_actions(), FIRST_PEER);
    let mut asked = Vec::new();
    let mut num_proofs_verified = 0;
    while let Some(request) = to_lister.pop() {
        asked.push(request.name());
        lister.handle_message(FIRST_PEER, request, NOW);
        let replies = messages_to(&lister.drain_actions(), FIRST_PEER);
        assert_eq!(replies.len(), 1);
        for reply in replies {
            asker.handle_message(FIRST_PEER, reply, NOW);
        }
        let unchecked = asker.drain_actions();
        num_proofs_verified += proof_checks(&unchecked).len();
        asker.actions.extend(unchecked);
        let actions = actions_with_proofs_checked(&mut asker);
        assert_eq!(disconnects(&actions), vec![]);
        to_lister = messages_to(&actions, FIRST_PEER);
    }
    // The first range, without a proof; the digests of the four with the one proof, which
    // is all the asker verifies; then a range a reply, the last with the proof.
    assert_eq!(
        asked,
        vec![
            "GetProvenRanges",
            "GetRangeDigests",
            "GetProvenRanges",
            "GetProvenRanges",
            "GetProvenRanges",
            "GetProvenRanges",
        ]
    );
    assert_eq!(num_proofs_verified, 1);
    assert_eq!(asker.proven_head().end, lister.proven_head().end);
    assert_eq!(asker.storage.chain_proof(), lister.storage.chain_proof());
    assert_eq!(asker.storage.checkpoint_heights(), vec![]);
    for after_height in [0, 1, 3, 4] {
        // The asker counted each range's entries itself.
        assert_eq!(
            stored_range(&asker, &hashes, after_height).map(|range| (
                range.last,
                range.last_height,
                range.digest
            )),
            stored_range(&lister, &hashes, after_height).map(|range| (
                range.last,
                range.last_height,
                range.digest
            )),
            "the range after height {after_height}"
        );
    }
    assert_eq!(
        stored_range(&asker, &hashes, 1).map(|range| range.num_entries),
        Some(2)
    );
    for block_hash in &hashes[1..] {
        assert_eq!(
            asker.storage.block_records(*block_hash),
            lister.storage.block_records(*block_hash)
        );
    }
}
