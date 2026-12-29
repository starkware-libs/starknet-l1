//! Syncing an interval from proofs (design §8.5), between two nodes in memory: one holds a
//! chain with transactions and a proven chain over it, and the other, new, syncs from it.
//! Every message one sends is handed to the other until neither has any left.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::iter::{once, repeat_with, successors};

use proptest::prelude::*;
use starknet_pq_ledger_core::{
    AccountPolicy, Amount, BoundedVec, CancelCount, Delay, LogicalKey, RoleLists, SigningKey,
    Triplet,
};

use crate::block::test_support::{header, relayed};
use crate::block::{BlockHeader, HeaderWithAuxPow, RelayedBlock};
use crate::chain_proof::ChainProof;
use crate::config::NodeConfig;
use crate::hash::{Address, BlockHash, TxHash};
use crate::interval_size::MAX_INTERVAL_TXS;
use crate::message::{BodiesReply, Message, TxsReply};
use crate::node::fast_sync::ProvenChainPart;
use crate::node::fast_sync::fast_sync_test::{
    FORMAT, FUNDED_ACCOUNTS, HashingVerifier, actions_with_proofs_checked, assert_guarded_entries,
    config_with_a_guarded_account, config_with_a_two_key_account, config_with_an_uncovered_account,
    digest, dropping_signatures_once_proven, extend_by_one_range, fold, four_digests, four_outputs,
    guarded_account_digests, guarded_node, listing, node_on_blocks_with_a_guarded_account,
    node_on_blocks_with_an_uncovered_transaction, node_on_blocks_with_transactions,
    node_on_blocks_with_two_uncovered_transactions, range_ends_at, replace_signatures_once_proven,
    stored_range, test_entry, two_key_node,
};
use crate::node::interval_sync::{
    EMPTY_LISTINGS_FREE_SECS, INTERVAL_REPLY_TIMEOUT_SECS, IntervalState, MAX_INTERVAL_BLOCKS,
    MAX_INTERVAL_SYNCS_PER_HEAD,
};
use crate::node::node_test::{
    CountingStorage, FUNDS, NOW, TestNode, announce, announce_fork, backup_key_config, balance,
    block_on, connect_with_work, deliver, deliver_listed, disconnects, extend_by, first_key,
    funded, messages_to, node_with, node_with_a_backup_key, node_with_policy, pool_peer,
    signed_by_first_key, store_proven_entry, txs_reply, upgraded, with_producer,
};
use crate::node::{
    Action, AuxProofRefusal, DisconnectReason, ExtendProvenChainError, ProvenEndProof,
    SubmitOutcome,
};
use crate::proof_check::ProofCheckId;
use crate::proven_range::ProvenRange;
use crate::proven_ranges_reply::{ListedRanges, ProvenRangesReply};
use crate::range_digests_reply::{DigestListing, RangeDigestsReply};
use crate::release_outcome::{
    FinalRelease, ReleaseEffect, ReleaseListEntry, ReleaseOutcome, release_commitment,
};
use crate::retention::Retention;
use crate::rules::test_support::rules;
use crate::storage::{
    AccountPolicyState, AccountRecord, Arrival, ArrivalSource, BlockStatus, DelayedTransfer,
    DelayedTransferKey, MemoryStorage, StateRow, StateStorage, Storage, WatcherState, WriteOp,
};
use crate::transaction::Transaction;
use crate::transaction::test_support::{
    TEST_NETWORK, address, body, key_hash, signed_by, signing_key, transaction,
};
use crate::transfer_status::{DelayedState, DelayedStatus, TransferStatusEntry};
use crate::tx_list_entry::{TxListEntry, listed_tx_hashes};
use crate::units::{ChainId, Height, PeerId};
use crate::upgrades::Upgrade;
use crate::upgrades::test_support::SECOND_UPGRADE;
use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{MAX_INTERVAL_ENTRIES, ProofBytes, ProofOutput};

/// The lister as the syncing node numbers it, and the syncing node as the lister does.
const LISTER: PeerId = PeerId(1);
const SYNCER: PeerId = PeerId(7);

/// A node that holds six blocks with transactions in blocks 1, 3, 4 and 6, and the hashes by
/// height, with the peer the syncing node is to it.
fn lister() -> (TestNode, Vec<BlockHash>, Vec<Transaction>) {
    with_the_syncer(node_on_blocks_with_transactions())
}

fn with_the_syncer(
    (mut lister, hashes, txs): (TestNode, Vec<BlockHash>, Vec<Transaction>),
) -> (TestNode, Vec<BlockHash>, Vec<Transaction>) {
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    (lister, hashes, txs)
}

/// A new node with the verifier, on the lister's genesis, that has just met the lister: its
/// first messages to it are not yet delivered.
fn syncer_meeting(lister: &TestNode) -> (TestNode, Vec<Action>) {
    meet_lister(node_with(funded(&FUNDED_ACCOUNTS)), lister)
}

fn meet_lister<S: Storage>(
    mut syncer: TestNode<S>,
    lister: &TestNode,
) -> (TestNode<S>, Vec<Action>) {
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let actions = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    (syncer, actions)
}

/// What `actions` send the lister after the handshake, which the two nodes exchanged when
/// each was connected to its peer.
fn sent_to_lister(actions: &[Action]) -> Vec<Message> {
    messages_to(actions, LISTER)
        .into_iter()
        .filter(|message| !matches!(message, Message::Handshake(_)))
        .collect()
}

/// What passed between the two nodes.
#[derive(Default)]
struct Exchange {
    /// The kinds of message the syncing node sent, in order.
    asked: Vec<&'static str>,
    /// The peers the syncing node disconnected, each with the reason.
    disconnected: Vec<(PeerId, DisconnectReason)>,
    /// The proofs the syncing node asked to have verified and was given no verdict of.
    unchecked_proofs: Vec<ProofCheckId>,
}

/// Hands each node the other's messages, starting with `first`, the syncing node's actions,
/// until neither sends any. Each proof the syncing node asks to have verified is checked at
/// once ([`actions_with_proofs_checked`]).
fn exchange(syncer: &mut TestNode, lister: &mut TestNode, first: Vec<Action>) -> Exchange {
    exchange_draining(syncer, lister, first, actions_with_proofs_checked)
}

/// [`exchange`], with the syncing node's actions taken by `drain`.
fn exchange_draining<S: Storage>(
    syncer: &mut TestNode<S>,
    lister: &mut TestNode,
    first: Vec<Action>,
    drain: fn(&mut TestNode<S>) -> Vec<Action>,
) -> Exchange {
    let mut exchange = Exchange::default();
    let mut actions = first;
    loop {
        exchange.disconnected.extend(disconnects(&actions));
        exchange
            .unchecked_proofs
            .extend(actions.iter().filter_map(|action| match action {
                Action::VerifyProof { check, .. } => Some(*check),
                _ => None,
            }));
        let to_lister = sent_to_lister(&actions);
        if to_lister.is_empty() {
            return exchange;
        }
        actions = Vec::new();
        for message in to_lister {
            exchange.asked.push(message.name());
            lister.handle_message(SYNCER, message, NOW);
            for reply in messages_to(&lister.drain_actions(), SYNCER) {
                syncer.handle_message(LISTER, reply, NOW);
                actions.extend(drain(syncer));
            }
        }
    }
}

/// Asserts that the syncing node holds `tx` as its body alone, marked with `range_start`.
fn assert_held_as_body(syncer: &TestNode, tx: &Transaction, range_start: BlockHash) {
    let entry = TxListEntry::of_transaction(tx, TEST_NETWORK);
    assert_eq!(syncer.storage.tx(entry.tx_hash), None);
    assert_eq!(syncer.storage.tx_body(entry.tx_hash), Some(tx.body.clone()));
    assert_eq!(syncer.storage.proven_by(&entry), Some(range_start));
}

fn count(asked: &[&str], kind: &str) -> usize {
    asked.iter().filter(|asked| **asked == kind).count()
}

#[test]
fn a_new_node_syncs_a_proven_interval_without_a_signature_and_ends_in_the_same_state() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    let at_6 = fold(fold(at_3, digests[2]), digests[3]);
    let ranges = [1, 3, 4, 6];
    let listed = listing(&hashes, &ranges, at_6);
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));

    let (mut syncer, first) = syncer_meeting(&lister);
    // Its first word after the handshake: the ranges after its head, not the headers.
    assert_eq!(
        sent_to_lister(&first),
        vec![Message::GetProvenRanges(hashes[0])]
    );
    assert!(!syncer.is_synced());
    // The sync of an interval is with the peer asked, and with no other.
    assert!(syncer.is_syncing_with(LISTER));
    assert!(!syncer.is_syncing_with(SYNCER));
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert!(!syncer.is_syncing_with(LISTER));

    // The listing, the headers up to its end (in as many pages as they take), the
    // transaction hashes and the bodies. No transaction was asked for whole, and with the
    // lister's head reached there is nothing more to ask.
    assert_eq!(exchange.asked[0], "GetProvenRanges");
    assert_eq!(count(&exchange.asked, "GetProvenRanges"), 1);
    assert_eq!(count(&exchange.asked, "GetBlockTxHashes"), 1);
    assert_eq!(count(&exchange.asked, "GetBodies"), 1);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    assert_eq!(
        exchange.asked.len(),
        3 + count(&exchange.asked, "GetHeaders")
    );
    assert_eq!(syncer.head(), lister.head());
    assert!(syncer.is_synced());
    for seed in [1, 2, 3] {
        assert_eq!(
            balance(&syncer, seed),
            balance(&lister, seed),
            "account {seed}"
        );
    }
    // It holds every transaction as its body alone, marked with the block its range starts
    // after, and verified no signature.
    assert_held_as_body(&syncer, &txs[0], hashes[0]);
    assert_held_as_body(&syncer, &txs[1], hashes[1]);
    assert_held_as_body(&syncer, &txs[2], hashes[1]);
    assert_held_as_body(&syncer, &txs[3], hashes[3]);
    assert_held_as_body(&syncer, &txs[4], hashes[4]);
    assert_eq!(syncer.metrics().signatures_verified, 0);
    assert_eq!(syncer.metrics().blocks_connected, 6);
    assert_eq!(syncer.metrics().txs_connected, 5);
    // The lister connected the same blocks one by one: what they came to is counted alike.
    let totals = lister.metrics().connected_by_signature_type;
    assert_eq!(totals.0.map(|totals| totals.num_txs), [0, 5, 0, 0, 0]);
    assert_eq!(syncer.metrics().connected_by_signature_type, totals);
    // Its proven chain is the lister's, row for row, so it can serve the same sync.
    assert_eq!(syncer.proven_head(), lister.proven_head());
    assert_eq!(syncer.storage.chain_proof(), lister.storage.chain_proof());
    for after_height in [0, 1, 3, 4] {
        assert_eq!(
            stored_range(&syncer, &hashes, after_height),
            stored_range(&lister, &hashes, after_height)
        );
    }
    for block_hash in &hashes[1..] {
        assert_eq!(
            syncer.storage.block_txs(*block_hash),
            lister.storage.block_txs(*block_hash)
        );
        assert_eq!(
            syncer.storage.block_undo(*block_hash),
            lister.storage.block_undo(*block_hash)
        );
    }
}

/// A lister on the chain with a guarded account, its proven chain over both blocks, and a
/// new node on the same genesis that has just met it, with its first messages.
fn guarded_account_sync() -> (
    TestNode,
    TestNode,
    Vec<Action>,
    Vec<BlockHash>,
    Vec<Transaction>,
) {
    let (mut lister, hashes, txs) = node_on_blocks_with_a_guarded_account();
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    let [first_digest, second_digest] = guarded_account_digests(&txs);
    let listed = listing(&hashes, &[1, 2], fold(first_digest, second_digest));
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    let mut syncer = guarded_node(config_with_a_guarded_account());
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    (lister, syncer, first, hashes, txs)
}

#[test]
fn test_a_new_node_syncs_a_co_signed_and_a_later_transaction_under_the_keys_their_block_lists() {
    let (mut lister, mut syncer, first, hashes, txs) = guarded_account_sync();
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(count(&exchange.asked, "GetBodies"), 1);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.metrics().signatures_verified, 0);
    // The same state, the transfer that waits included.
    assert_eq!(syncer.storage.state_rows(), lister.storage.state_rows());
    assert_eq!(
        syncer
            .storage
            .first_delayed_transfer(DelayedTransferKey::from_bytes([0; 16]))
            .map(|(_, delayed_transfer)| delayed_transfer.tx_hash()),
        Some(txs[1].tx_hash(TEST_NETWORK))
    );
    assert_held_as_body(&syncer, &txs[1], hashes[1]);
    assert_held_as_body(&syncer, &txs[2], hashes[1]);
    assert_guarded_entries(&syncer, hashes[2]);
    assert_eq!(syncer.proven_head(), lister.proven_head());
}

/// A release in a block of an interval synced from proofs is logged with that block and
/// counted, as a release in a block the node took on its own is.
#[test]
fn test_a_release_in_a_synced_interval_is_logged_and_counted() {
    let (mut lister, mut hashes, txs) = node_on_blocks_with_a_guarded_account();
    // The co-signed transfer of block 2 waits two hours, and the block on it stamped when it is
    // due releases it. The nodes' clocks stay at `NOW`: they take a block stamped that far
    // ahead.
    let delay = Delay::TwoHours.seconds();
    lister.config.max_future_timestamp_secs = 2 * delay;
    let requested_at = lister.chain().get(hashes[2]).unwrap().header.timestamp;
    let due_time = requested_at + delay;
    let released = [FinalRelease {
        tx_hash: txs[1].tx_hash(TEST_NETWORK),
        outcome: ReleaseOutcome::Released,
    }];
    let release_block = relayed(
        BlockHeader {
            release_commitment: release_commitment(&released),
            timestamp: due_time,
            ..header(hashes[2], 3)
        },
        vec![],
    );
    announce(&mut lister, PeerId(1), &release_block);
    assert_eq!(lister.head().hash, release_block.hash());
    hashes.push(release_block.hash());
    let released_status = Ok(Some(DelayedStatus {
        state: DelayedState::Released {
            block_hash: release_block.hash(),
            height: lister.head().height,
        },
        release_time: due_time,
    }));
    assert_eq!(
        lister.delayed_status(txs[1].tx_hash(TEST_NETWORK)),
        released_status
    );
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    // The second range ends at the release block, which holds no transaction.
    let [first_digest, second_digest] = guarded_account_digests(&txs);
    let listed = listing(&hashes, &[1, 3], fold(first_digest, second_digest));
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));

    let mut config = config_with_a_guarded_account();
    config.max_future_timestamp_secs = 2 * delay;
    let mut syncer = guarded_node(config);
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    // Synced from the proof: no signature verified.
    assert_eq!(syncer.metrics().signatures_verified, 0);
    assert_eq!(syncer.metrics().blocks_connected, 3);
    assert_eq!(
        syncer.delayed_status(txs[1].tx_hash(TEST_NETWORK)),
        released_status
    );
    // The synced release block's list is stored with it, as when it is executed alone: the
    // guarded account's transfer, released.
    assert_eq!(
        syncer.storage().block_releases(release_block.hash()),
        Some(vec![ReleaseListEntry {
            tx_hash: txs[1].tx_hash(TEST_NETWORK),
            effect: ReleaseEffect::Released,
        }])
    );
    // And so are its entries in the status index: the request, and the release.
    let status: HashMap<BlockHash, TransferStatusEntry> = syncer
        .storage()
        .transfer_status(txs[1].tx_hash(TEST_NETWORK))
        .into_iter()
        .collect();
    assert_eq!(
        status,
        HashMap::from([
            (
                hashes[2],
                TransferStatusEntry::Requested {
                    release_time: due_time,
                }
            ),
            (
                release_block.hash(),
                TransferStatusEntry::Examined(ReleaseEffect::Released)
            ),
        ])
    );
    let metrics = syncer.metrics();
    assert_eq!(
        (
            metrics.releases_released,
            metrics.releases_rescheduled,
            metrics.releases_dropped_canceled,
            metrics.releases_dropped_insufficient_funds,
        ),
        (1, 0, 0, 0)
    );
}

#[test]
fn past_the_proven_chain_a_node_syncs_by_signatures() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    let listed = listing(&hashes, &[1, 3], at_3);
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));

    let (mut syncer, first) = syncer_meeting(&lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    // Blocks 1 to 3 on the proof; then the lister lists nothing more, and blocks 4 to 6 come
    // as any synced block does, their two transactions whole.
    assert_eq!(count(&exchange.asked, "GetProvenRanges"), 2);
    assert_eq!(count(&exchange.asked, "GetBodies"), 1);
    assert_held_as_body(&syncer, &txs[2], hashes[1]);
    assert_eq!(
        syncer.storage.tx(txs[3].tx_hash(TEST_NETWORK)),
        Some(txs[3].clone())
    );
    assert_eq!(
        syncer.storage.tx(txs[4].tx_hash(TEST_NETWORK)),
        Some(txs[4].clone())
    );
    assert_eq!(syncer.metrics().signatures_verified, 2);
    assert_eq!(syncer.proven_head().end, hashes[3]);
    for seed in [1, 2, 3] {
        assert_eq!(
            balance(&syncer, seed),
            balance(&lister, seed),
            "account {seed}"
        );
    }
}

#[test]
fn a_node_syncs_one_interval_after_another_each_from_the_chain_proof_of_the_one_before() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let at_3 = fold(digests[0], digests[1]);
    let at_6 = fold(fold(at_3, digests[2]), digests[3]);
    let to_height_3 = listing(&hashes, &[1, 3], at_3);
    assert_eq!(lister.extend_proven_chain(hashes[0], &to_height_3), Ok(()));

    let (mut syncer, first) = syncer_meeting(&lister);
    let actions =
        exchange_until_an_interval_is_committed(&mut syncer, &mut lister, first, |_| Vec::new());
    assert_eq!(syncer.head().hash, hashes[3]);
    assert_eq!(syncer.storage.chain_proof(), lister.storage.chain_proof());
    // The lister's proven chain reaches its head before the syncer's next request comes.
    let to_height_6 = listing(&hashes, &[4, 6], at_6);
    assert_eq!(lister.extend_proven_chain(hashes[3], &to_height_6), Ok(()));
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetProvenRanges"]);
    let exchange = exchange(&mut syncer, &mut lister, actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.metrics().intervals_committed, 2);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    assert_eq!(syncer.metrics().signatures_verified, 0);
    assert_eq!(syncer.proven_head().end, hashes[6]);
    // The second proof was checked from the output of the first, and took its place.
    assert_eq!(syncer.storage.chain_proof(), lister.storage.chain_proof());
}

#[test]
fn a_transaction_the_proof_does_not_cover_is_fetched_whole_and_its_signature_verified() {
    let (mut lister, hashes, txs) = with_the_syncer(node_on_blocks_with_an_uncovered_transaction());
    // Of block 3's two transactions the proof covers the second alone.
    let output = digest(&[&txs[0], &txs[2]]);
    let listed = listing(&hashes, &[3], output);
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));

    let (mut syncer, first) = meet_lister(node_with(config_with_an_uncovered_account()), &lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_held_as_body(&syncer, &txs[0], hashes[0]);
    assert_held_as_body(&syncer, &txs[2], hashes[0]);
    assert_eq!(
        syncer.storage.tx(txs[1].tx_hash(TEST_NETWORK)),
        Some(txs[1].clone())
    );
    assert_eq!(
        syncer
            .storage
            .proven_by(&TxListEntry::of_transaction(&txs[1], TEST_NETWORK)),
        None
    );
    // That one, and the two of the blocks past the proven chain.
    assert_eq!(syncer.metrics().signatures_verified, 3);
}

#[test]
fn test_an_interval_flushes_earlier_restorations_only_when_it_completes_or_faults() {
    for verifies in [true, false] {
        let (lister, config, hashes, txs) = node_on_blocks_with_two_uncovered_transactions();
        let (mut lister, hashes, txs) = with_the_syncer((lister, hashes, txs));
        let [covered_tx, first_tx, last_tx, payment_a, payment_b] = txs.as_slice() else {
            unreachable!("the lister has five transactions")
        };
        let range_listing = listing(&hashes, &[3], digest(&[covered_tx]));
        assert_eq!(
            lister.extend_proven_chain(hashes[0], &range_listing),
            Ok(())
        );
        let syncer = TestNode::new(config, CountingStorage::default(), rules(), NOW).unwrap();
        let (mut syncer, _) = meet_lister(syncer, &lister);

        // Verify the proof ahead so the last signed copy commits the interval immediately.
        let ranges = ListedRanges::new(range_listing.range_ends().to_vec()).unwrap();
        syncer.handle_message(
            LISTER,
            Message::ProvenRanges(ProvenRangesReply::WithoutProof(ranges)),
            NOW,
        );
        let actions = syncer.drain_actions();
        exchange_draining(&mut syncer, &mut lister, actions, |node| {
            let mut actions = actions_with_proofs_checked(node);
            actions.retain(|action| {
                !matches!(
                    action,
                    Action::Send {
                        message: Message::GetListedTxs(_),
                        ..
                    }
                )
            });
            actions
        });

        // Interleave two restorations with the two signed copies the interval still needs.
        let payments = [payment_a, payment_b];
        let entries = payments.map(|tx| store_proven_entry(&mut syncer.storage, tx));
        let payment_hashes = listed_tx_hashes(&entries);
        syncer.handle_message(LISTER, Message::TxAnnounce(payment_hashes.clone()), NOW);
        assert_eq!(
            sent_to_lister(&syncer.drain_actions()),
            vec![Message::GetTxs(payment_hashes)]
        );
        // The listed key with its signature of another transaction.
        let forged_copy = (!verifies).then(|| Transaction {
            body: last_tx.body.clone(),
            authorization: RoleLists::from_single_signers(
                Some(
                    SigningKey::slh_dsa_sha2_128f(&[2; 48])
                        .authorize_tx(&first_tx.tx_hash(TEST_NETWORK)),
                ),
                None,
            ),
        });
        let final_tx = forged_copy.as_ref().unwrap_or(last_tx);
        let writes_before_reply = syncer.storage.num_writes;
        syncer.handle_message(
            LISTER,
            txs_reply(&[payment_a, first_tx, payment_b, final_tx]),
            NOW,
        );
        assert_eq!(
            syncer.storage.restoration_writes,
            vec![(writes_before_reply + 1, 2)]
        );
        assert_eq!(syncer.storage.num_writes, writes_before_reply + 2);
        for (entry, tx) in entries.iter().zip(payments) {
            assert_eq!(syncer.storage.listed_tx(entry).as_ref(), Some(tx));
        }
        if verifies {
            assert_eq!(syncer.head().hash, hashes[3]);
            assert_eq!(syncer.metrics().intervals_committed, 1);
        } else {
            let actions = syncer.drain_actions();
            assert_eq!(
                disconnects(&actions),
                vec![(LISTER, DisconnectReason::InvalidAuthorization)]
            );
            assert!(matches!(
                actions.last(),
                Some(Action::Ban { peer: LISTER, .. })
            ));
        }
    }
}

#[test]
fn test_an_entry_proven_on_a_dropped_branch_is_taken_again_with_the_interval_that_covers_it() {
    let (mut lister, hashes, txs) = lister();
    let mut syncer = node_with(funded(&FUNDED_ACCOUNTS));
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let peer = pool_peer(&mut syncer, 3);

    // The syncing node first proves a sibling of block 1 containing block 3's first entry.
    replace_signatures_once_proven(&mut syncer.config);
    deliver(&mut syncer, peer, &txs[1]);
    let sibling = block_on(hashes[0], &[&txs[1]], 9);
    announce(&mut syncer, peer, &sibling);
    extend_by_one_range(
        &mut syncer,
        &[hashes[0], sibling.hash()],
        0,
        1,
        digest(&[&txs[1]]),
    );
    syncer.replace_signatures(1);

    // Blocks 1 and 2 take its place. The mark remains, and the entry stays out of the pool.
    deliver(&mut syncer, peer, &txs[0]);
    announce(&mut syncer, peer, &lister.relayed(hashes[1]));
    announce(&mut syncer, peer, &lister.relayed(hashes[2]));
    assert_eq!(syncer.head().hash, hashes[2]);
    assert_eq!(syncer.proven_head().end, hashes[0]);
    assert_held_as_body(&syncer, &txs[1], hashes[0]);
    assert!(!syncer.pool().contains(txs[1].tx_hash(TEST_NETWORK)));

    // Both nodes prove to block 2, and the lister on to block 3, which holds the entry.
    let at_2 = digest(&[&txs[0]]);
    extend_by_one_range(&mut syncer, &hashes, 0, 2, at_2);
    extend_by_one_range(&mut lister, &hashes, 0, 2, at_2);
    let range_listing = listing(&hashes, &[3], fold(at_2, digest(&[&txs[1], &txs[2]])));
    assert_eq!(
        lister.extend_proven_chain(hashes[2], &range_listing),
        Ok(())
    );
    let first_actions = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first_actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.proven_head().end, hashes[3]);
    // The entry's mark stays the one it was first written with.
    assert_held_as_body(&syncer, &txs[1], hashes[0]);
    assert_held_as_body(&syncer, &txs[2], hashes[2]);
}

/// A node where account 5 has two keys, either of which signs alone: [`first_key`], of a
/// scheme no proof covers, and test key 6.
fn node_with_an_uncovered_key(config: NodeConfig) -> TestNode {
    let mut keys = [
        first_key().public_key().clone(),
        signing_key(6).public_key().clone(),
    ];
    keys.sort();
    let keys = keys.map(|key| LogicalKey::new(key, None).unwrap());
    let policy = AccountPolicy::new(
        BoundedVec::new(keys.to_vec()).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    node_with_policy(config, 5, policy)
}

#[test]
fn test_a_transaction_the_proof_does_not_cover_is_the_copy_its_block_lists() {
    let account_body = body(5, 0, 1, 2, 10);
    let tx_hash = account_body.tx_hash(TEST_NETWORK);
    let by_first_key = signed_by_first_key(account_body.clone());
    let by_second_key = signed_by(6, account_body);
    let mut config = config_with_a_two_key_account();
    config.genesis_accounts.push((address(3), Amount(FUNDS)));
    // The lister's block 1 holds the copy the account's first key signed, whose scheme the
    // proof does not cover, and a transaction it covers.
    let mut lister = node_with_an_uncovered_key(config.clone());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut lister, 3);
    let genesis = lister.head().hash;
    let other = transaction(2, 0, 1, 3, 10);
    deliver(&mut lister, announcer, &by_first_key);
    deliver(&mut lister, announcer, &other);
    let block = block_on(genesis, &[&by_first_key, &other], 1);
    announce(&mut lister, announcer, &block);
    let hashes = vec![genesis, block.hash()];
    assert_eq!(lister.head().hash, hashes[1]);
    let listed = listing(&hashes, &[1], digest(&[&other]));
    assert_eq!(lister.extend_proven_chain(genesis, &listed), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    // The syncing node pools the copy the second key signed.
    let mut syncer = node_with_an_uncovered_key(config);
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut syncer, 3);
    deliver(&mut syncer, announcer, &by_second_key);

    // It asks for the copy the block lists, and executes the block under its key.
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(count(&exchange.asked, "GetListedTxs"), 1);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    let entry = TxListEntry::of_transaction(&by_first_key, TEST_NETWORK);
    assert_eq!(syncer.storage.tx(tx_hash), Some(by_first_key));
    assert_eq!(syncer.storage.proven_by(&entry), None);
}

#[test]
fn a_transaction_of_the_interval_whose_signature_does_not_verify_bans_its_peer_as_a_fault() {
    let account_body = body(5, 0, 1, 2, 10);
    let by_first_key = signed_by_first_key(account_body.clone());
    let mut config = config_with_a_two_key_account();
    config.genesis_accounts.push((address(3), Amount(FUNDS)));
    // The lister's block 1 holds a transaction the proof does not cover, which the syncing
    // node fetches whole, and one it covers.
    let mut lister = node_with_an_uncovered_key(config.clone());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut lister, 3);
    let genesis = lister.head().hash;
    let other = transaction(2, 0, 1, 3, 10);
    deliver(&mut lister, announcer, &by_first_key);
    deliver(&mut lister, announcer, &other);
    let block = block_on(genesis, &[&by_first_key, &other], 1);
    announce(&mut lister, announcer, &block);
    let hashes = vec![genesis, block.hash()];
    let listed = listing(&hashes, &[1], digest(&[&other]));
    assert_eq!(lister.extend_proven_chain(genesis, &listed), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    let mut syncer = node_with_an_uncovered_key(config);
    syncer.set_proof_verifier(Box::new(HashingVerifier));

    // The lister serves the interval, but the copy it sends of the transaction fetched whole
    // carries the listed key and a signature of another hash.
    let forged = Transaction {
        body: account_body,
        authorization: RoleLists::from_single_signers(
            Some(first_key().authorize_tx(&other.tx_hash(TEST_NETWORK))),
            None,
        ),
    };
    let mut actions = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let mut forged_sent = false;
    while !sent_to_lister(&actions).is_empty() {
        let mut next = Vec::new();
        for message in sent_to_lister(&actions) {
            let replies = if matches!(message, Message::GetListedTxs(_)) {
                forged_sent = true;
                vec![Message::Txs(TxsReply {
                    txs: vec![forged.clone()],
                    not_found: vec![],
                })]
            } else {
                lister.handle_message(SYNCER, message, NOW);
                messages_to(&lister.drain_actions(), SYNCER)
            };
            for reply in replies {
                syncer.handle_message(LISTER, reply, NOW);
                next.extend(syncer.drain_actions());
            }
        }
        actions = next;
    }
    assert!(forged_sent, "the transaction was never asked for whole");
    let banned: Vec<PeerId> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Ban { peer, .. } => Some(*peer),
            _ => None,
        })
        .collect();
    assert_eq!(banned, vec![LISTER]);
    assert_eq!(syncer.metrics().invalid_signatures, 1);
    assert_eq!(syncer.metrics().intervals_faulted, 1);
    assert_eq!(syncer.metrics().intervals_abandoned, 0);
    assert_eq!(syncer.head().hash, genesis);
    assert_eq!(syncer.storage.num_txs(), 0);
}

/// A change to one row of a lister's proven chain, given the lister and its hashes.
type Tamper = Box<dyn Fn(&TestNode, &[BlockHash]) -> WriteOp>;

/// The lister with ranges to heights 1 and 3 under a chain proof at height 3, after
/// `tamper` changed a row of it. Returns what the syncing node did.
fn sync_from_a_lister_with(tamper: Tamper) -> (TestNode, Exchange) {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let listed = listing(&hashes, &[1, 3], fold(digests[0], digests[1]));
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    let write = tamper(&lister, &hashes);
    lister.storage.write(vec![write]);
    let (mut syncer, first) = syncer_meeting(&lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    (syncer, exchange)
}

#[test]
fn an_interval_whose_proof_does_not_hold_is_discarded_whole_and_its_peer_disconnected() {
    let other_output = ProofOutput([7; 32]);
    let cases: Vec<(&str, Tamper, ExtendProvenChainError)> = vec![
        (
            "a proof of other entries",
            Box::new(move |lister, _| WriteOp::PutChainProof {
                chain_proof: ChainProof {
                    proof: ProofBytes::new(other_output.0.to_vec()).unwrap(),
                    ..lister.storage.chain_proof().unwrap()
                },
            }),
            ExtendProvenChainError::ProofRejected,
        ),
        (
            "a proof of another format",
            Box::new(|lister, _| WriteOp::PutChainProof {
                chain_proof: ChainProof {
                    format: 0,
                    ..lister.storage.chain_proof().unwrap()
                },
            }),
            ExtendProvenChainError::WrongFormat { found: 0 },
        ),
    ];
    for (name, tamper, error) in cases {
        let (syncer, exchange) = sync_from_a_lister_with(tamper);
        assert_eq!(
            exchange.disconnected,
            vec![(LISTER, DisconnectReason::InvalidProvenRanges(error))],
            "{name}"
        );
        // Nothing of the interval was written: no block, no transaction, no state.
        assert_eq!(syncer.head().height, Height(0), "{name}");
        assert_eq!(syncer.storage.num_txs(), 0, "{name}");
        assert_eq!(syncer.storage.num_block_undos(), 0, "{name}");
        assert_eq!(balance(&syncer, 1), FUNDS, "{name}");
        assert_eq!(syncer.storage.chain_proof(), None, "{name}");
        assert_eq!(syncer.proven_head().end_height, Height(0), "{name}");
        assert!(syncer.is_synced(), "{name}");
    }
}

#[test]
fn an_interval_of_more_transactions_than_the_cap_disconnects_its_peer() {
    // The interval's blocks hold five transactions: with as many left under the cap when their
    // hashes arrive it is written, and with one fewer it is not.
    for num_txs_left in [5, 4] {
        let (mut lister, hashes, txs) = lister();
        let output = digest(&txs.iter().collect::<Vec<_>>());
        let listed = listing(&hashes, &[6], output);
        assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
        let (mut syncer, mut actions) = syncer_meeting(&lister);
        while kinds_sent_to_lister(&actions) != ["GetBlockTxHashes"] {
            let sent = sent_to_lister(&actions);
            assert!(
                !sent.is_empty(),
                "the transaction hashes were never asked for"
            );
            for message in sent {
                lister.handle_message(SYNCER, message, NOW);
            }
            for reply in messages_to(&lister.drain_actions(), SYNCER) {
                syncer.handle_message(LISTER, reply, NOW);
            }
            actions = syncer.drain_actions();
        }
        syncer.interval_sync.as_mut().unwrap().num_txs = MAX_INTERVAL_TXS - num_txs_left;
        let exchange = exchange(&mut syncer, &mut lister, actions);
        if num_txs_left == 5 {
            assert_eq!(exchange.disconnected, vec![]);
            assert_eq!(syncer.head(), lister.head());
        } else {
            let too_many = ExtendProvenChainError::TooManyTxs {
                num_txs: MAX_INTERVAL_TXS + 1,
            };
            assert_eq!(
                exchange.disconnected,
                vec![(LISTER, DisconnectReason::InvalidProvenRanges(too_many))]
            );
            assert_eq!(count(&exchange.asked, "GetBodies"), 0);
            assert_nothing_written(&syncer);
        }
    }
}

#[test]
fn a_peer_that_lists_nothing_in_time_and_no_other_peer_is_synced_from_by_signatures() {
    let (lister, hashes, _) = lister();
    let (mut syncer, first) = syncer_meeting(&lister);
    assert_eq!(
        sent_to_lister(&first),
        vec![Message::GetProvenRanges(hashes[0])]
    );
    // No answer. Just before the deadline the node still waits.
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS - 1);
    assert!(sent_to_lister(&syncer.drain_actions()).is_empty());
    // At the deadline it gives the proofs up, with no penalty, and with no other peer to
    // ask it asks this one for headers.
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    let asked: Vec<&str> = sent_to_lister(&actions).iter().map(Message::name).collect();
    assert_eq!(asked, vec!["GetHeaders"]);
    assert!(!syncer.is_synced());
}

/// No header backs the sync of an interval a peer was asked for, or has listed: the node
/// asked on the work the peer's `Handshake` claims, and a listing carries no proof of work.
/// The first header of the interval that passed its checks backs it until the interval is
/// written.
#[test]
fn a_header_of_an_interval_backs_its_sync_from_the_first_checked_until_it_is_written() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    extend_by_one_range(&mut lister, &hashes, 0, 1, digests[0]);
    let (mut syncer, first) = syncer_meeting(&lister);
    assert_eq!(
        sent_to_lister(&first),
        vec![Message::GetProvenRanges(hashes[0])]
    );
    assert!(!syncer.is_synced());
    assert!(!syncer.has_header_backed_sync());

    // The listing arrives, and the node asks for the interval's headers.
    for message in sent_to_lister(&first) {
        lister.handle_message(SYNCER, message, NOW);
    }
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
    }
    let header_requests = sent_to_lister(&syncer.drain_actions());
    let asked: Vec<&str> = header_requests.iter().map(Message::name).collect();
    assert_eq!(asked, vec!["GetHeaders"]);
    assert!(!syncer.has_header_backed_sync());

    // The headers arrive.
    for message in header_requests {
        lister.handle_message(SYNCER, message, NOW);
    }
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
    }
    assert_eq!(syncer.head().height, Height(0));
    assert!(syncer.has_header_backed_sync());

    // The rest of the interval, and of the lister's chain after it by signatures.
    let first = actions_with_proofs_checked(&mut syncer);
    exchange(&mut syncer, &mut lister, first);
    assert_eq!(syncer.head().hash, lister.head().hash);
    assert!(!syncer.has_header_backed_sync());
}

#[test]
fn a_peer_that_lists_an_interval_and_stops_serving_it_is_disconnected_and_nothing_is_written() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    extend_by_one_range(&mut lister, &hashes, 0, 1, digests[0]);
    let (mut syncer, first) = syncer_meeting(&lister);
    // The listing arrives; the headers the node then asks for never do.
    for message in sent_to_lister(&first) {
        lister.handle_message(SYNCER, message, NOW);
    }
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
    }
    let asked: Vec<&str> = sent_to_lister(&syncer.drain_actions())
        .iter()
        .map(Message::name)
        .collect();
    assert_eq!(asked, vec!["GetHeaders"]);
    // Well past the deadline of a sync by signatures, the node still waits: a bulk reply
    // can be slow, and one that came late would lose the interval.
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS - 1);
    assert_eq!(disconnects(&syncer.drain_actions()), vec![]);
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(LISTER, DisconnectReason::SyncRequestTimedOut)]
    );
    assert_eq!(syncer.metrics().intervals_faulted, 1);
    assert_eq!(syncer.head().height, Height(0));
    assert_eq!(syncer.storage.num_txs(), 0);
    assert!(syncer.is_synced());
}

#[test]
fn a_node_without_a_verifier_syncs_by_signatures_from_the_start() {
    let (mut lister, hashes, txs) = lister();
    extend_by_one_range(&mut lister, &hashes, 0, 1, digest(&[&txs[0]]));
    let mut syncer = node_with(funded(&FUNDED_ACCOUNTS));
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(count(&exchange.asked, "GetProvenRanges"), 0);
    assert_eq!(count(&exchange.asked, "GetBodies"), 0);
    assert_eq!(syncer.metrics().signatures_verified, 5);
    assert_eq!(
        syncer.storage.tx(txs[0].tx_hash(TEST_NETWORK)),
        Some(txs[0].clone())
    );
}

#[test]
fn the_blocks_of_a_synced_interval_are_undone_like_any_other() {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let listed = listing(&hashes, &[1, 3], fold(digests[0], digests[1]));
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    let (mut syncer, first) = syncer_meeting(&lister);
    exchange(&mut syncer, &mut lister, first);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(balance(&syncer, 1), balance(&lister, 1));

    // A branch from genesis with more work and no transaction: every block of the interval
    // is reverted from the undo record it was written with, and the proven chain goes with
    // them.
    let peer = pool_peer(&mut syncer, 9);
    let mut parent = hashes[0];
    let mut blocks = Vec::new();
    for salt in 50..57 {
        let block: RelayedBlock = block_on(parent, &[], salt);
        parent = block.hash();
        blocks.push(block);
    }
    announce_fork(&mut syncer, peer, &blocks);
    assert_eq!(syncer.head().hash, parent);
    for seed in [1, 2, 3] {
        assert_eq!(balance(&syncer, seed), FUNDS, "account {seed}");
    }
    assert_eq!(syncer.proven_head().end, hashes[0]);
    assert_eq!(syncer.storage.chain_proof(), None);
    assert_eq!(stored_range(&syncer, &hashes, 0), None);
}

/// The kinds of message `actions` send the lister, in order.
fn kinds_sent_to_lister(actions: &[Action]) -> Vec<&'static str> {
    sent_to_lister(actions).iter().map(Message::name).collect()
}

#[test]
fn an_interval_whose_transactions_the_node_holds_is_committed_at_once_and_keeps_their_signatures() {
    let (mut lister, hashes, txs) = lister();
    extend_by_one_range(&mut lister, &hashes, 0, 1, digest(&[&txs[0]]));
    // The syncing node has the interval's one transaction in its pool, signature verified.
    let mut syncer = node_with(funded(&FUNDED_ACCOUNTS));
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let source = pool_peer(&mut syncer, 5);
    deliver(&mut syncer, source, &txs[0]);
    assert_eq!(syncer.metrics().signatures_verified, 1);
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);

    // No body was asked for: with the transaction lists in, the interval was complete.
    assert_eq!(count(&exchange.asked, "GetBodies"), 0);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.proven_head().end, hashes[1]);
    // The row keeps the signature the node verified, and the pool lets the transaction go.
    assert_eq!(
        syncer.storage.tx(txs[0].tx_hash(TEST_NETWORK)),
        Some(txs[0].clone())
    );
    assert_eq!(
        syncer
            .storage
            .proven_by(&TxListEntry::of_transaction(&txs[0], TEST_NETWORK)),
        None
    );
    assert!(syncer.pool().is_empty());
}

/// A syncing node that has the listing of one range to height 1, the headers and the
/// transaction lists, and now waits for the bodies it asked the lister for.
fn syncer_waiting_for_bodies() -> (TestNode, Vec<BlockHash>) {
    let (mut lister, hashes, txs) = lister();
    extend_by_one_range(&mut lister, &hashes, 0, 1, digest(&[&txs[0]]));
    let (mut syncer, first) = syncer_meeting(&lister);
    let mut to_lister = sent_to_lister(&first);
    while !matches!(to_lister.as_slice(), [Message::GetBodies(_)]) {
        assert!(
            !to_lister.is_empty(),
            "the sync stopped before it asked for bodies"
        );
        let mut next = Vec::new();
        for message in to_lister {
            lister.handle_message(SYNCER, message, NOW);
            for reply in messages_to(&lister.drain_actions(), SYNCER) {
                syncer.handle_message(LISTER, reply, NOW);
                next.extend(sent_to_lister(&syncer.drain_actions()));
            }
        }
        to_lister = next;
    }
    (syncer, hashes)
}

#[test]
fn replies_that_bring_nothing_the_node_waits_for_do_not_hold_the_sync_open() {
    let (mut syncer, _) = syncer_waiting_for_bodies();
    let deadline = NOW + INTERVAL_REPLY_TIMEOUT_SECS;
    // The peer answers, again and again, with no body and with a body nobody asked for.
    let unasked = transaction(3, 7, 1, 2, 10).body.clone();
    for reply in [
        BodiesReply::default(),
        BodiesReply {
            bodies: vec![unasked],
            not_found: vec![],
        },
    ] {
        syncer.handle_message(LISTER, Message::Bodies(reply), deadline - 1);
        assert!(syncer.drain_actions().is_empty());
    }
    // The deadline stands where the request set it.
    syncer.tick(deadline);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(LISTER, DisconnectReason::SyncRequestTimedOut)]
    );
    assert_eq!(syncer.head().height, Height(0));
}

#[test]
fn a_block_the_interval_s_peer_announces_meanwhile_asks_it_for_no_other_headers() {
    let (mut lister, hashes, txs) = lister();
    extend_by_one_range(&mut lister, &hashes, 0, 1, digest(&[&txs[0]]));
    let (mut syncer, first) = syncer_meeting(&lister);
    for message in sent_to_lister(&first) {
        lister.handle_message(SYNCER, message, NOW);
    }
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
    }
    assert_eq!(
        kinds_sent_to_lister(&syncer.drain_actions()),
        vec!["GetHeaders"]
    );
    // A block on a parent the node does not hold would start a sync of headers with its
    // announcer. This announcer is serving the interval's headers: a second request would
    // be answered on the same connection, and its page taken for the interval's.
    let head_block: RelayedBlock = block_on(hashes[6], &[], 60);
    let actions = announce(&mut syncer, LISTER, &head_block);
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), Vec::<&str>::new());
}

/// The kinds of message `actions` send `peer`.
fn kinds_sent_to(actions: &[Action], peer: PeerId) -> Vec<&'static str> {
    messages_to(actions, peer)
        .iter()
        .map(Message::name)
        .collect()
}

#[test]
fn a_peer_that_lists_nothing_gives_way_to_the_next_and_signatures_come_once_none_lists() {
    let (lister, hashes, _) = lister();
    let (mut syncer, first) = syncer_meeting(&lister);
    assert_eq!(kinds_sent_to_lister(&first), vec!["GetProvenRanges"]);
    // A second peer with as much work connects while the first is asked for its ranges: no
    // other sync starts while an interval may.
    let second = PeerId(2);
    let actions = connect_with_work(&mut syncer, second.0, true, lister.head().total_work);
    assert_eq!(kinds_sent_to(&actions, second), vec!["Handshake"]);

    // The first lists nothing, with no penalty: the second is asked for an interval, and
    // the first waits, since a sync by signatures would move the head it would start at.
    syncer.handle_message(
        LISTER,
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        NOW,
    );
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), Vec::<&str>::new());
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::GetProvenRanges(hashes[0])]
    );

    // The second lists nothing either: no peer is left to give an interval, and both are
    // synced from by signatures.
    syncer.handle_message(
        second,
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        NOW,
    );
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    assert_eq!(kinds_sent_to(&actions, second), vec!["GetHeaders"]);
    assert_eq!(syncer.head().hash, hashes[0]);
    assert_eq!(syncer.metrics().intervals_declined, 2);
    assert_eq!(syncer.metrics().intervals_faulted, 0);
}

#[test]
fn an_interval_with_a_header_of_another_upgrade_disconnects_its_peer() {
    let (mut lister, _, _) = lister_proven_to_block_3();
    // The syncing node follows a second upgrade from block 3 on. The lister's blocks do not.
    let syncer = node_with(upgraded(funded(&FUNDED_ACCOUNTS)));
    let (mut syncer, first) = meet_lister(syncer, &lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(
        exchange.disconnected,
        vec![(
            LISTER,
            DisconnectReason::WrongUpgradeId {
                theirs: Upgrade::LAUNCH.id
            }
        )]
    );
    assert_eq!(syncer.head().height, Height::GENESIS);
}

#[test]
fn an_interval_across_the_activation_ends_in_the_state_of_its_lister() {
    // The last block before the activation holds a payment by the account's first key, whose
    // scheme no proof covers, and the block after it one by the backup key.
    let by_first_key = signed_by_first_key(body(1, 0, 2, 2, 100));
    let by_backup_key = signed_by(1, body(1, 1, 2, 2, 100));
    let mut lister = node_with_a_backup_key(backup_key_config());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let source = pool_peer(&mut lister, 3);
    let mut hashes = vec![lister.head().hash];
    for txs in [&[][..], &[&by_first_key], &[&by_backup_key]] {
        for tx in txs {
            deliver(&mut lister, source, tx);
        }
        extend_by(&mut lister, source, txs);
        hashes.push(lister.head().hash);
    }
    assert_eq!(lister.head().height, SECOND_UPGRADE.height);
    let listed = listing(
        &hashes,
        &[SECOND_UPGRADE.height.0],
        digest(&[&by_backup_key]),
    );
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();

    let mut syncer = node_with_a_backup_key(backup_key_config());
    let waiting_payment = signed_by_first_key(body(3, 0, 2, 2, 100));
    assert_eq!(
        syncer.submit_transaction(waiting_payment, NOW),
        SubmitOutcome::Pool
    );
    let (mut syncer, first) = meet_lister(syncer, &lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    // The interval does not touch the waiting payment's sender, so only the change of upgrade
    // has the payment checked again.
    assert!(syncer.pool().is_empty());
    // A refused interval falls back to signatures and ends in the same state: the count shows
    // that this one was taken.
    assert_eq!(syncer.metrics().intervals_committed, 1);
    assert_eq!(syncer.storage.state_rows(), lister.storage.state_rows());
}

#[test]
fn past_the_most_interval_syncs_at_one_head_every_peer_is_synced_from_by_signatures() {
    let (lister, hashes, _) = lister();
    let (mut syncer, first) = syncer_meeting(&lister);
    assert_eq!(kinds_sent_to_lister(&first), vec!["GetProvenRanges"]);
    // One peer more than the syncs the node starts at one head, each claiming more work: as
    // a peer that connects again and again under a new ID would.
    let num_peers = u64::try_from(MAX_INTERVAL_SYNCS_PER_HEAD).unwrap() + 1;
    let others: Vec<PeerId> = (2..=num_peers).map(PeerId).collect();
    for peer in &others {
        connect_with_work(&mut syncer, peer.0, true, lister.head().total_work);
    }
    let peers: Vec<PeerId> = once(LISTER).chain(others.iter().copied()).collect();

    // The peers take so long that empty listings count. Each peer asked lists nothing, and the
    // next is asked, up to the last sync the node may start.
    let now = NOW + EMPTY_LISTINGS_FREE_SECS;
    let mut asked = vec![LISTER];
    for _ in 1..MAX_INTERVAL_SYNCS_PER_HEAD {
        let last = asked[asked.len() - 1];
        syncer.handle_message(last, Message::ProvenRanges(ProvenRangesReply::Nothing), now);
        let actions = syncer.drain_actions();
        let asked_now: Vec<PeerId> = peers
            .iter()
            .copied()
            .filter(|peer| {
                messages_to(&actions, *peer) == vec![Message::GetProvenRanges(hashes[0])]
            })
            .collect();
        assert_eq!(asked_now.len(), 1, "after {last:?} listed nothing");
        assert_eq!(kinds_sent_to_lister(&actions), Vec::<&str>::new());
        asked.extend(asked_now);
    }
    assert_eq!(asked, peers[..MAX_INTERVAL_SYNCS_PER_HEAD].to_vec());

    // The last one asked lists nothing too: the node starts no more at this head, and syncs from
    // every peer by signatures, the one it never asked included.
    let last = asked[asked.len() - 1];
    syncer.handle_message(last, Message::ProvenRanges(ProvenRangesReply::Nothing), now);
    let actions = syncer.drain_actions();
    for peer in &peers {
        assert_eq!(
            kinds_sent_to(&actions, *peer),
            vec!["GetHeaders"],
            "to {peer:?}"
        );
    }
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(
        syncer.metrics().intervals_declined,
        u64::try_from(MAX_INTERVAL_SYNCS_PER_HEAD).unwrap()
    );
}

/// [`lister`] with its proven chain over all six blocks, which then replaced the signatures the
/// chain covers and deleted what `retention` lets go.
fn lister_keeping(retention: Retention) -> (TestNode, Vec<BlockHash>) {
    let (mut lister, hashes, txs) = lister();
    let [_, _, _, at_6] = four_outputs(&four_digests(&txs));
    let listed = listing(&hashes, &[1, 3, 4, 6], at_6);
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    lister.config.replace_proven_signatures = true;
    lister.config.retention = retention;
    lister.tick(NOW);
    lister.drain_actions();
    (lister, hashes)
}

/// A node that keeps every body, and no signature a proof covers.
fn archive_lister() -> (TestNode, Vec<BlockHash>) {
    lister_keeping(dropping_signatures_once_proven())
}

/// [`exchange`] with several listers, each under the ID the syncing node knows it by. Returns
/// the peers the syncing node asked for ranges, in order, and those it disconnected.
fn exchange_with_listers(
    syncer: &mut TestNode,
    listers: &mut BTreeMap<PeerId, TestNode>,
    first: Vec<Action>,
) -> (Vec<PeerId>, Vec<(PeerId, DisconnectReason)>) {
    let (mut asked_for_ranges, mut disconnected) = (Vec::new(), Vec::new());
    let mut actions = first;
    while !actions.is_empty() {
        disconnected.extend(disconnects(&actions));
        let mut next_actions = Vec::new();
        for (peer, lister) in listers.iter_mut() {
            for message in messages_to(&actions, *peer) {
                match message {
                    // The two nodes met when each was connected to its peer.
                    Message::Handshake(_) => continue,
                    Message::GetProvenRanges(_) => asked_for_ranges.push(*peer),
                    _ => {}
                }
                lister.handle_message(SYNCER, message, NOW);
                for reply in messages_to(&lister.drain_actions(), SYNCER) {
                    syncer.handle_message(*peer, reply, NOW);
                    next_actions.extend(actions_with_proofs_checked(syncer));
                }
            }
        }
        actions = next_actions;
    }
    (asked_for_ranges, disconnected)
}

#[test]
fn a_new_node_syncs_from_the_archive_node_it_asks_after_pruned_ones() {
    // One pruned peer, and as many as the syncs the node starts at one head.
    for num_pruned in [1, MAX_INTERVAL_SYNCS_PER_HEAD] {
        let (archive, hashes) = archive_lister();
        let mut listers: BTreeMap<PeerId, TestNode> = (1..)
            .map(PeerId)
            .zip(
                repeat_with(|| lister_keeping(Retention::pruned(2)).0)
                    .take(num_pruned)
                    .chain(once(archive)),
            )
            .collect();
        let mut syncer = node_with(funded(&FUNDED_ACCOUNTS));
        syncer.set_proof_verifier(Box::new(HashingVerifier));
        let mut first = Vec::new();
        for (peer, lister) in &listers {
            first.extend(connect_with_work(
                &mut syncer,
                peer.0,
                true,
                lister.head().total_work,
            ));
        }

        let (asked, disconnected) = exchange_with_listers(&mut syncer, &mut listers, first);
        assert_eq!(
            syncer.head().hash,
            hashes[6],
            "behind {num_pruned} pruned peers"
        );
        assert_eq!(syncer.proven_head().end, hashes[6]);
        // Each pruned peer said at once that it has nothing, and none got a bad point for it.
        assert_eq!(asked, listers.keys().copied().collect::<Vec<_>>());
        assert_eq!(disconnected, vec![]);
        for peer in listers.keys() {
            assert_eq!(syncer.peer(*peer).unwrap().bad_points, 0, "{peer:?}");
        }
        assert_eq!(syncer.metrics().intervals_committed, 1);
        assert_eq!(syncer.metrics().signatures_verified, 0);
    }
}

#[test]
fn a_node_that_holds_the_blocks_takes_from_an_archive_node_the_ranges_a_pruned_one_deleted() {
    let (pruned, hashes) = lister_keeping(Retention::pruned(2));
    let (archive, _) = archive_lister();
    let mut listers = BTreeMap::from([(PeerId(1), pruned), (PeerId(2), archive)]);
    // It synced its six blocks by their signatures, and its proven chain is at genesis.
    let (mut asker, ..) = node_on_blocks_with_transactions();
    pool_peer(&mut asker, 2);
    asker.drain_actions();
    for (now, asked, proven_height) in [(NOW, PeerId(1), 0), (NOW + 1, PeerId(2), 6)] {
        asker.tick(now);
        let actions = asker.drain_actions();
        assert_eq!(
            exchange_with_listers(&mut asker, &mut listers, actions),
            (vec![asked], vec![])
        );
        assert_eq!(asker.proven_head().end, hashes[proven_height]);
    }
    assert_eq!(asker.peer(PeerId(1)).unwrap().bad_points, 0);
}

#[test]
fn a_new_node_of_each_retention_syncs_from_an_archive_node_without_signatures_and_restarts() {
    let (archive, hashes) = archive_lister();
    // The archive node dropped its signatures, so the sync has the proofs alone to go by.
    let (_, _, txs) = lister();
    for tx in &txs {
        assert_eq!(archive.storage.tx(tx.tx_hash(TEST_NETWORK)), None);
    }
    let mut listers = BTreeMap::from([(LISTER, archive)]);
    // The first body each node keeps, under a head at 6 and with ranges that end at 1, 3, 4, 6.
    for (retention, first_body) in [
        (Retention::pruned(2), 5),
        (Retention::archive(2, 20), 1),
        (Retention::full_archive(), 1),
    ] {
        let mut config = funded(&FUNDED_ACCOUNTS);
        config.replace_proven_signatures = true;
        config.retention = retention;
        let (mut syncer, first) = meet_lister(node_with(config.clone()), &listers[&LISTER]);
        let (_, disconnected) = exchange_with_listers(&mut syncer, &mut listers, first);
        assert_eq!(disconnected, vec![], "{retention:?}");
        syncer.tick(NOW);

        let mut restarted = TestNode::new(config, syncer.into_storage(), rules(), NOW).unwrap();
        restarted.set_proof_verifier(Box::new(HashingVerifier));
        restarted.tick(NOW);
        let archive = &listers[&LISTER];
        assert_eq!(restarted.head(), archive.head(), "{retention:?}");
        assert_eq!(
            restarted.proven_head(),
            archive.proven_head(),
            "{retention:?}"
        );
        assert_eq!(
            restarted.storage.chain_proof(),
            archive.storage.chain_proof()
        );
        assert_eq!(
            restarted.storage.prune_floors().bodies,
            Height(first_body),
            "{retention:?}"
        );
        for (height, hash) in (0..).zip(&hashes).skip(1) {
            assert_eq!(
                restarted.storage.block_txs(*hash).is_some(),
                height >= first_body,
                "{retention:?} at {height}"
            );
        }
    }
}

#[test]
fn a_peer_that_lists_nothing_in_time_gives_way_to_the_next_peer() {
    let (lister, hashes, _) = lister();
    let (mut syncer, first) = syncer_meeting(&lister);
    assert_eq!(kinds_sent_to_lister(&first), vec!["GetProvenRanges"]);
    let second = PeerId(2);
    connect_with_work(&mut syncer, second.0, true, lister.head().total_work);

    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), Vec::<&str>::new());
    assert_eq!(
        messages_to(&actions, second),
        vec![Message::GetProvenRanges(hashes[0])]
    );
    // The first one's listing, when it comes, is no reply to anything asked.
    syncer.handle_message(
        LISTER,
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        NOW + INTERVAL_REPLY_TIMEOUT_SECS,
    );
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), Vec::<&str>::new());
    assert_eq!(kinds_sent_to(&actions, second), Vec::<&str>::new());
}

#[test]
fn a_block_another_peer_announces_while_an_interval_syncs_waits_for_the_interval() {
    let (mut lister, hashes, txs) = lister();
    extend_by_one_range(&mut lister, &hashes, 0, 1, digest(&[&txs[0]]));
    let (mut syncer, first) = syncer_meeting(&lister);
    for message in sent_to_lister(&first) {
        lister.handle_message(SYNCER, message, NOW);
    }
    let mut actions = Vec::new();
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
        actions.extend(syncer.drain_actions());
    }
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);

    // A peer that claimed no more work than the node announces a block on a parent the node
    // does not hold. A sync with it now would move the head, and the interval, which starts
    // there, would be discarded once fetched: it starts none.
    let second = pool_peer(&mut syncer, 2);
    let announced: RelayedBlock = block_on(hashes[6], &[], 60);
    let announce_actions = announce(&mut syncer, second, &announced);
    assert_eq!(disconnects(&announce_actions), vec![]);
    assert_eq!(kinds_sent_to(&announce_actions, second), Vec::<&str>::new());

    // The interval is fetched and committed. The lister, asked for the next one, lists
    // nothing; the announcer is then asked for an interval from the new head.
    let exchange = exchange(&mut syncer, &mut lister, actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head().hash, hashes[1]);
    assert_eq!(syncer.proven_head().end, hashes[1]);
    assert_eq!(
        syncer
            .interval_sync
            .as_ref()
            .map(|sync| (sync.peer, sync.after)),
        Some((second, hashes[1]))
    );
    assert_eq!(syncer.metrics().intervals_committed, 1);
    assert_eq!(syncer.metrics().intervals_declined, 1);
    assert_eq!(syncer.metrics().signatures_verified, 0);

    // The announcer lists nothing either. It claimed no more work than the node holds, and is
    // still asked for the headers of the block it announced, as the lister is for the rest of
    // its chain.
    syncer.handle_message(
        second,
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        NOW,
    );
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to(&actions, second), vec!["GetHeaders"]);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    assert_eq!(syncer.metrics().intervals_declined, 2);
}

fn queue_key(release_time: u64, sequence_number: u64) -> DelayedTransferKey {
    DelayedTransferKey {
        release_time,
        sequence_number,
    }
}

/// A transfer of 500 that waits, told from the others by `tx_byte`.
fn queued_transfer(tx_byte: u8) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash::from([tx_byte; 32]),
        Address::from([1; 32]),
        1_000,
        CancelCount(0),
        Amount(0),
        1,
        starknet_pq_ledger_core::Transfers::new(vec![starknet_pq_ledger_core::Transfer {
            recipient: Address::from([0xee; 32]),
            amount: Amount(500),
        }])
        .expect("one transfer is a list of transfers"),
    )
    .expect("one record for one transfer")
}

#[test]
fn test_the_interval_state_reads_the_queue_through_the_rows_its_blocks_wrote() {
    // The node's state holds four rows of the queue and a counter of 4.
    let mut storage = MemoryStorage::new();
    storage.write(
        [(10, 0, 1), (10, 1, 2), (20, 2, 3), (30, 3, 4)]
            .into_iter()
            .map(|(release_time, sequence_number, tx_byte)| {
                StateRow::DelayedTransfer(
                    queue_key(release_time, sequence_number),
                    Some(queued_transfer(tx_byte)),
                )
            })
            .chain([StateRow::DelayedSequence(4)])
            .map(WriteOp::PutStateRow)
            .collect(),
    );
    // With no row written, the interval's state reads the node's.
    let mut state = IntervalState::new(&storage);
    assert_eq!(
        state.first_delayed_transfer(queue_key(0, 0)),
        Some((queue_key(10, 0), queued_transfer(1)))
    );
    assert_eq!(state.next_delayed_sequence_number(), 4);

    // The interval's blocks delete the first two rows, write over the third, and add one
    // before it, one between the node's last two and one after them.
    state.add_block(
        &[
            StateRow::DelayedTransfer(queue_key(10, 0), None),
            StateRow::DelayedTransfer(queue_key(10, 1), None),
            StateRow::DelayedTransfer(queue_key(20, 2), Some(queued_transfer(13))),
            StateRow::DelayedTransfer(queue_key(15, 4), Some(queued_transfer(5))),
            StateRow::DelayedTransfer(queue_key(25, 5), Some(queued_transfer(6))),
            StateRow::DelayedTransfer(queue_key(40, 6), Some(queued_transfer(7))),
            StateRow::DelayedSequence(7),
        ]
        .map(WriteOp::PutStateRow),
    );
    assert_eq!(state.next_delayed_sequence_number(), 7);
    let queue = [
        (queue_key(15, 4), queued_transfer(5)),
        (queue_key(20, 2), queued_transfer(13)),
        (queue_key(25, 5), queued_transfer(6)),
        (queue_key(30, 3), queued_transfer(4)),
        (queue_key(40, 6), queued_transfer(7)),
    ];
    // From every key around the rows, the read is the first row of the merged queue there.
    for release_time in 0..=41 {
        for sequence_number in 0..=7 {
            let from = queue_key(release_time, sequence_number);
            assert_eq!(
                state.first_delayed_transfer(from),
                queue.iter().find(|(key, _)| *key >= from).cloned(),
                "from {from:?}"
            );
        }
    }
    assert_eq!(
        state.first_delayed_transfer(queue_key(u64::MAX, u64::MAX)),
        None
    );
}

/// A node's state that counts the searches of its queue.
struct CountingState {
    storage: MemoryStorage,
    num_queue_searches: Cell<usize>,
}

impl StateStorage for CountingState {
    fn account(&self, address: Address) -> AccountRecord {
        self.storage.account(address)
    }

    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.storage.account_policy_state(address)
    }

    fn watcher(&self, address: Address) -> WatcherState {
        self.storage.watcher(address)
    }

    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        self.num_queue_searches
            .set(self.num_queue_searches.get() + 1);
        self.storage.first_delayed_transfer(from)
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        self.storage.next_delayed_sequence_number()
    }
}

/// The node's state holds the released rows until the interval is written, so without the start
/// of the queue each block would read all of them.
#[test]
fn a_block_of_an_interval_reads_no_row_that_an_earlier_block_released() {
    const NUM_BLOCKS: u64 = 10;
    let mut storage = MemoryStorage::new();
    storage.write(
        (0..=NUM_BLOCKS)
            .map(|index| {
                StateRow::DelayedTransfer(queue_key(index, index), Some(queued_transfer(1)))
            })
            .map(WriteOp::PutStateRow)
            .collect(),
    );
    let base = CountingState {
        storage,
        num_queue_searches: Cell::new(0),
    };
    let mut state = IntervalState::new(&base);
    for released in 0..NUM_BLOCKS {
        let key = queue_key(released, released);
        state.add_block(&[WriteOp::PutStateRow(StateRow::DelayedTransfer(key, None))]);
        assert_eq!(base.num_queue_searches.get(), 0, "block {released}");
        assert_eq!(
            state.first_delayed_transfer(queue_key(0, 0)),
            Some((queue_key(released + 1, released + 1), queued_transfer(1)))
        );
        assert_eq!(base.num_queue_searches.replace(0), 1, "block {released}");
    }
}

proptest! {
    /// Differential: an interval's state reads the queue as a storage that took the same writes.
    /// Each block releases rows from the front of the queue, then queues others.
    #[test]
    fn the_queue_of_an_interval_is_that_of_a_storage_with_its_blocks(
        node_release_times in proptest::collection::vec(0..4_u64, 0..12),
        blocks in proptest::collection::vec(
            (0..5_usize, proptest::collection::vec(0..4_u64, 0..4)),
            1..8,
        ),
    ) {
        let mut sequence_numbers = 0..;
        let mut queue_rows = |release_times: Vec<u64>| -> Vec<WriteOp> {
            release_times
                .into_iter()
                .zip(&mut sequence_numbers)
                .map(|(release_time, sequence_number)| {
                    let key = queue_key(release_time, sequence_number);
                    let tx_byte = u8::try_from(sequence_number).unwrap();
                    StateRow::DelayedTransfer(key, Some(queued_transfer(tx_byte)))
                })
                .map(WriteOp::PutStateRow)
                .collect()
        };
        let node_writes = queue_rows(node_release_times);
        let [mut node, mut expected] = [MemoryStorage::new(), MemoryStorage::new()];
        node.write(node_writes.clone());
        expected.write(node_writes);
        let mut state = IntervalState::new(&node);
        for (num_released, release_times) in blocks {
            let first_key = |from| expected.first_delayed_transfer(from).map(|(key, _)| key);
            let released = successors(first_key(queue_key(0, 0)), |key| first_key(key.successor()?));
            let writes: Vec<WriteOp> = released
                .take(num_released)
                .map(|key| WriteOp::PutStateRow(StateRow::DelayedTransfer(key, None)))
                .chain(queue_rows(release_times))
                .collect();
            state.add_block(&writes);
            expected.write(writes);
            for release_time in 0..=4 {
                for sequence_number in 0..=40 {
                    let from = queue_key(release_time, sequence_number);
                    prop_assert_eq!(
                        state.first_delayed_transfer(from),
                        expected.first_delayed_transfer(from),
                        "from {:?}", from
                    );
                }
            }
        }
    }
}

/// The lister with a proven chain of two ranges, which end at its blocks 1 and 3.
fn lister_proven_to_block_3() -> (TestNode, Vec<BlockHash>, Vec<Transaction>) {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let listed = listing(&hashes, &[1, 3], fold(digests[0], digests[1]));
    assert_eq!(lister.extend_proven_chain(hashes[0], &listed), Ok(()));
    (lister, hashes, txs)
}

/// The header of the lister's block `block_hash` with the AuxPoW the lister stores for it, as
/// the lister announces or lists it.
fn stored_with_aux_pow(lister: &TestNode, block_hash: BlockHash) -> HeaderWithAuxPow {
    HeaderWithAuxPow {
        header: lister.storage.header(block_hash).unwrap().header,
        aux_pow: lister.storage.aux_pow(block_hash).unwrap(),
    }
}

/// A syncing node that holds the whole interval of the lister's blocks 1 to 3 and waits for
/// the verdict of its proof, with the name of that check; the lister, and the hashes by
/// height.
fn syncer_awaiting_the_verdict() -> (TestNode, TestNode, Vec<BlockHash>, ProofCheckId) {
    let (mut lister, hashes, _) = lister_proven_to_block_3();
    let (mut syncer, first) =
        meet_lister(node_with(with_producer(funded(&FUNDED_ACCOUNTS))), &lister);
    let exchange = exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(count(&exchange.asked, "GetBodies"), 1);
    let [check] = exchange.unchecked_proofs[..] else {
        panic!("one proof to verify, got {:?}", exchange.unchecked_proofs);
    };
    (syncer, lister, hashes, check)
}

#[test]
fn a_complete_interval_waits_for_the_verdict_with_no_deadline_and_is_executed_and_written_then() {
    let (mut syncer, lister, hashes, check) = syncer_awaiting_the_verdict();
    // Nothing is committed before the verdict. Each body stays in the interval
    // while the peer owes nothing and no deadline passes.
    let sync = syncer.interval_sync.as_ref().expect("the sync waits");
    assert!(sync.check.is_some());
    assert_eq!(sync.bodies.len(), 3);
    for block in &sync.blocks {
        assert_eq!(block.stored.validated_secs, None);
    }
    for entry in sync.blocks.iter().flat_map(|block| &block.tx_list) {
        assert_eq!(
            sync.bodies.get(&entry.tx_hash),
            lister.storage.tx_body(entry.tx_hash).as_ref()
        );
    }
    assert_eq!(syncer.head().height, Height(0));
    assert_eq!(syncer.storage.num_txs(), 0);
    assert_eq!(balance(&syncer, 1), FUNDS);
    syncer.tick(NOW + 1_000);
    assert_eq!(syncer.drain_actions(), vec![]);
    assert!(!syncer.is_synced());
    // The headers of the interval back the sync while its blocks, all held, are not written.
    assert!(syncer.has_header_backed_sync());

    assert_eq!(syncer.on_proof_verdict(check, true, NOW + 1_000), None);
    assert_eq!(syncer.head().hash, hashes[3]);
    // The blocks are validated when the interval is committed, after their headers arrived.
    for block_hash in &hashes[1..=3] {
        let stored = syncer.chain().get(*block_hash).unwrap();
        assert_eq!(stored.arrival.time_secs, NOW);
        assert_eq!(stored.validated_secs, Some(NOW + 1_000));
        assert_eq!(syncer.storage.header(*block_hash), Some(*stored));
    }
    assert_eq!(syncer.proven_head(), lister.proven_head());
    assert_eq!(syncer.storage.num_txs(), 3);
    // The peer holds more work still: its next interval is asked for.
    assert_eq!(
        kinds_sent_to_lister(&syncer.drain_actions()),
        vec!["GetProvenRanges"]
    );
}

#[test]
fn a_header_the_interval_peer_announces_starts_no_request_for_lists_beside_the_interval() {
    let (mut syncer, lister, hashes, check) = syncer_awaiting_the_verdict();
    let announced = stored_with_aux_pow(&lister, hashes[1]);
    // A header with the work of the node's chain, whose list the node would ask its
    // announcer for: the peer's next `BlockTxHashes` is the interval's to read.
    syncer.handle_message(LISTER, Message::HeaderAnnounce(Box::new(announced)), NOW);
    assert_eq!(
        syncer.chain().get(hashes[1]).unwrap().status,
        BlockStatus::HeaderOnly
    );
    assert_eq!(sent_to_lister(&syncer.drain_actions()), vec![]);
    assert!(syncer.interval_sync.is_some());
    // Nor is the header queued: a queue would pass for a sync by signatures under way.
    assert!(syncer.peer(LISTER).unwrap().header_queue.is_empty());
    // The peer is marked instead, to be synced from once the interval ends.
    assert!(syncer.peer(LISTER).unwrap().announced_during_interval);

    assert_eq!(syncer.on_proof_verdict(check, true, NOW), None);
    assert_eq!(syncer.head().hash, hashes[3]);
    // The peer holds more work still: its next interval is asked for, not its headers.
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetProvenRanges"]);
}

#[test]
fn a_header_announced_while_its_interval_waits_keeps_its_arrival_when_the_interval_commits() {
    let (mut syncer, lister, hashes, check) = syncer_awaiting_the_verdict();
    let announcer = pool_peer(&mut syncer, 2);
    let announced = stored_with_aux_pow(&lister, hashes[1]);
    syncer.handle_message(
        announcer,
        Message::HeaderAnnounce(Box::new(announced)),
        NOW + 500,
    );
    let live_arrival = Arrival {
        time_secs: NOW + 500,
        source: ArrivalSource::Live,
    };
    assert_eq!(syncer.chain().get(hashes[1]).unwrap().arrival, live_arrival);
    assert_eq!(syncer.head().height, Height(0));

    assert_eq!(syncer.on_proof_verdict(check, true, NOW + 1_000), None);
    assert_eq!(syncer.head().hash, hashes[3]);
    let stored = *syncer.chain().get(hashes[1]).unwrap();
    assert_eq!(stored.arrival, live_arrival);
    assert_eq!(stored.status, BlockStatus::Stored);
    assert_eq!(stored.validated_secs, Some(NOW + 1_000));
    assert_eq!(syncer.storage.header(hashes[1]), Some(stored));
    // The blocks above it came with the interval alone, and no earlier than their parent.
    for block_hash in &hashes[2..=3] {
        assert_eq!(
            syncer.chain().get(*block_hash).unwrap().arrival,
            Arrival {
                time_secs: NOW + 500,
                source: ArrivalSource::Synced,
            }
        );
    }
}

#[test]
fn a_header_of_a_later_page_arrives_when_its_page_came_and_no_earlier_than_its_stored_parent() {
    let (mut lister, hashes, _) = lister_proven_to_block_3();
    let mut config = with_producer(funded(&FUNDED_ACCOUNTS));
    config.max_headers_per_reply = 2;
    let (mut syncer, mut actions) = meet_lister(node_with(config), &lister);
    // Up to the node's request for the interval's headers.
    loop {
        let to_lister = sent_to_lister(&actions);
        if matches!(to_lister[..], [Message::GetHeaders(_)]) {
            break;
        }
        assert!(!to_lister.is_empty(), "the sync stopped before its headers");
        actions = Vec::new();
        for message in to_lister {
            lister.handle_message(SYNCER, message, NOW);
            for reply in messages_to(&lister.drain_actions(), SYNCER) {
                syncer.handle_message(LISTER, reply, NOW);
                actions.extend(syncer.drain_actions());
            }
        }
    }
    // The node holds the headers of blocks 1 and 2 before the interval lists them.
    let announcer = pool_peer(&mut syncer, 2);
    for block_hash in &hashes[1..=2] {
        let announced = stored_with_aux_pow(&lister, *block_hash);
        syncer.handle_message(
            announcer,
            Message::HeaderAnnounce(Box::new(announced)),
            NOW + 100,
        );
    }
    syncer.drain_actions();
    let live_arrival = Arrival {
        time_secs: NOW + 100,
        source: ArrivalSource::Live,
    };
    assert_eq!(syncer.chain().get(hashes[2]).unwrap().arrival, live_arrival);

    // The first page comes later than the held headers did, and the second after the clock
    // stepped back, to a time still past theirs.
    let first_page = vec![
        stored_with_aux_pow(&lister, hashes[1]),
        stored_with_aux_pow(&lister, hashes[2]),
    ];
    syncer.handle_message(LISTER, Message::Headers(first_page), NOW + 110);
    let asked = syncer.drain_actions();
    assert_eq!(kinds_sent_to_lister(&asked), vec!["GetHeaders"]);
    let second_page = vec![stored_with_aux_pow(&lister, hashes[3])];
    syncer.handle_message(LISTER, Message::Headers(second_page), NOW + 105);
    let rest = syncer.drain_actions();
    let exchange = exchange_draining(&mut syncer, &mut lister, rest, TestNode::drain_actions);
    let [check] = exchange.unchecked_proofs[..] else {
        panic!("one proof to verify, got {:?}", exchange.unchecked_proofs);
    };
    assert_eq!(syncer.on_proof_verdict(check, true, NOW + 106), None);
    assert_eq!(syncer.head().hash, hashes[3]);

    // The held header keeps its arrival. The one above it arrived with its own page, not
    // with the page that listed its parent again.
    assert_eq!(syncer.chain().get(hashes[2]).unwrap().arrival, live_arrival);
    let last = *syncer.chain().get(hashes[3]).unwrap();
    assert_eq!(
        last.arrival,
        Arrival {
            time_secs: NOW + 105,
            source: ArrivalSource::Synced,
        }
    );
    assert_eq!(last.validated_secs, Some(NOW + 106));
}

#[test]
fn the_verdict_of_an_interval_whose_peer_left_commits_it_if_it_verifies_and_disconnects_nobody() {
    for verifies in [true, false] {
        let (mut syncer, _, hashes, check) = syncer_awaiting_the_verdict();
        syncer.peer_disconnected(LISTER, NOW);
        assert_eq!(syncer.drain_actions(), vec![]);
        // The interval is all held: it still waits for the verdict.
        assert!(!syncer.is_synced());
        assert!(syncer.template().is_none());
        assert_eq!(syncer.on_proof_verdict(check, verifies, NOW), None);
        assert_eq!(disconnects(&syncer.drain_actions()), vec![]);
        assert!(syncer.is_synced());
        let head = if verifies { hashes[3] } else { hashes[0] };
        assert_eq!(syncer.head().hash, head, "verifies: {verifies}");
        // A mining call is answered on the head the verdict left.
        assert_eq!(
            syncer
                .request_template(NOW)
                .map(|template| template.parent_hash),
            Some(head)
        );
        assert_eq!(syncer.proven_head().end, head, "verifies: {verifies}");
    }
}

#[test]
fn an_interval_sync_pauses_the_production_of_a_node_that_has_caught_up() {
    let (lister, hashes, _) = lister_proven_to_block_3();
    let mut syncer = node_with(with_producer(funded(&FUNDED_ACCOUNTS)));
    // A peer with no more work than the node: there is nothing to sync, so it has caught up.
    pool_peer(&mut syncer, 5);
    syncer.tick(NOW);
    let candidate = syncer.request_candidate(address(50), NOW).unwrap();

    let (mut syncer, asked) = meet_lister(syncer, &lister);
    assert_eq!(kinds_sent_to_lister(&asked), vec!["GetProvenRanges"]);
    assert!(syncer.template().is_none());
    assert_eq!(
        syncer.submit_aux_proof(candidate.block_hash, &[], NOW),
        Err(AuxProofRefusal::Syncing)
    );

    // The peer lists no interval in time: the node syncs from it by signatures, and produces.
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    assert_eq!(
        kinds_sent_to_lister(&syncer.drain_actions()),
        vec!["GetHeaders"]
    );
    assert!(!syncer.is_synced());
    assert_eq!(syncer.template().unwrap().parent_hash, hashes[0]);
}

#[test]
fn a_proof_that_does_not_verify_disconnects_the_interval_s_peer_and_nothing_is_written() {
    let (mut syncer, _, hashes, check) = syncer_awaiting_the_verdict();
    assert_eq!(syncer.on_proof_verdict(check, false, NOW), None);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(
            LISTER,
            DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::ProofRejected)
        )]
    );
    assert_eq!(syncer.head().hash, hashes[0]);
    assert_eq!(syncer.storage.num_txs(), 0);
    assert!(syncer.is_synced());
}

#[test]
fn an_interval_whose_start_is_no_longer_the_head_at_the_verdict_is_synced_by_signatures() {
    let (mut syncer, _, hashes, check) = syncer_awaiting_the_verdict();
    // Another peer's block lands on the head while the proof is verified.
    let other = pool_peer(&mut syncer, 5);
    let block: RelayedBlock = block_on(hashes[0], &[], 9);
    announce(&mut syncer, other, &block);
    assert_eq!(syncer.head().hash, block.hash());
    syncer.drain_actions();

    assert_eq!(syncer.on_proof_verdict(check, true, NOW), None);
    let actions = syncer.drain_actions();
    // The proof was the peer's to give and it verified: no fault. Its blocks were derived
    // for a head that moved, so they are fetched again, by signatures.
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    assert_eq!(syncer.head().hash, block.hash());
    assert_eq!(syncer.proven_head().end, hashes[0]);
    assert_eq!(syncer.storage.num_txs(), 0);
    // The peer declined nothing at the head the node holds now: should the proven chain reach
    // that head, it is asked for an interval from there.
    assert_eq!(syncer.metrics().intervals_declined, 1);
    assert!(!syncer.declined_an_interval(LISTER));
}

#[test]
fn test_bodies_from_another_network_do_not_match_or_reach_proof_verification() {
    let (mut lister, hashes, _) = lister_proven_to_block_3();
    let (mut syncer, first) = syncer_meeting(&lister);
    // The network is an input to hashing. The returned bodies cannot satisfy the request.
    syncer.config.chain_id = ChainId::from_static("OTHER");
    let exchange = exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
    assert_eq!(
        exchange.asked,
        [
            "GetProvenRanges",
            "GetHeaders",
            "GetBlockTxHashes",
            "GetBodies"
        ]
    );
    assert_eq!(exchange.unchecked_proofs, vec![]);
    assert_eq!(syncer.head().hash, hashes[0]);
    assert_eq!(syncer.proven_head().end, hashes[0]);
    assert_eq!(syncer.storage.num_txs(), 0);
    assert!(exchange.disconnected.is_empty());
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(LISTER, DisconnectReason::SyncRequestTimedOut)]
    );
}

#[test]
fn test_a_proven_entry_uses_the_listed_keys_when_the_pool_holds_other_signatures() {
    let account_body = body(5, 0, 1, 2, 10);
    let tx_hash = account_body.tx_hash(TEST_NETWORK);
    let by_first_key = signed_by(5, account_body.clone());
    let by_second_key = signed_by(6, account_body);
    // The lister holds the copy the account's first key signed, in block 1, and a proven
    // chain over it.
    let mut lister = two_key_node(config_with_a_two_key_account());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut lister, 3);
    let genesis = lister.head().hash;
    deliver(&mut lister, announcer, &by_first_key);
    let block = block_on(genesis, &[&by_first_key], 1);
    announce(&mut lister, announcer, &block);
    let hashes = vec![genesis, block.hash()];
    assert_eq!(lister.head().hash, hashes[1]);
    let output = HashingVerifier
        .range_digest(&[test_entry(tx_hash, key_hash(5))])
        .expect("an entry");
    let listed = listing(&hashes, &[1], output);
    assert_eq!(lister.extend_proven_chain(genesis, &listed), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();
    // The syncing node holds the copy the second key signed, in its pool.
    let mut syncer = two_key_node(config_with_a_two_key_account());
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut syncer, 3);
    deliver(&mut syncer, announcer, &by_second_key);
    assert_eq!(syncer.pool().transaction(tx_hash), Some(&by_second_key));

    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_held_as_body(&syncer, &by_first_key, genesis);
    let first_entry = TxListEntry::of_transaction(&by_first_key, TEST_NETWORK);
    let second_entry = TxListEntry::of_transaction(&by_second_key, TEST_NETWORK);
    assert_eq!(
        syncer.storage.block_txs(block.hash()),
        Some(vec![first_entry])
    );
    assert!(!syncer.storage.has_entry(&second_entry));
}

#[test]
fn test_a_pending_block_keeps_its_signature_beside_the_entry_an_interval_proved() {
    let account_body = |price: u128| body(5, 0, price, 2, 10);
    let included = account_body(1);
    let tx_hash = included.tx_hash(TEST_NETWORK);
    let by_first_key = signed_by(5, included.clone());
    let by_second_key = signed_by(6, included);
    let first_entry = TxListEntry::of_transaction(&by_first_key, TEST_NETWORK);
    let second_entry = TxListEntry::of_transaction(&by_second_key, TEST_NETWORK);
    // The lister holds the copy the account's first key signed, in block 1, and a proven
    // chain over it.
    let mut lister = two_key_node(config_with_a_two_key_account());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let announcer = pool_peer(&mut lister, 3);
    let genesis = lister.head().hash;
    deliver(&mut lister, announcer, &by_first_key);
    let block = block_on(genesis, &[&by_first_key], 1);
    announce(&mut lister, announcer, &block);
    let hashes = vec![genesis, block.hash()];
    assert_eq!(lister.head().hash, hashes[1]);
    let output = HashingVerifier
        .range_digest(&[test_entry(tx_hash, key_hash(5))])
        .expect("an entry");
    let listed = listing(&hashes, &[1], output);
    assert_eq!(lister.extend_proven_chain(genesis, &listed), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();

    // The syncing node pools a dearer transaction of the account's first nonce, so the copy
    // the second key signed, which a block on genesis lists, waits and is held for that
    // block. The block also lists a transaction the node does not have yet.
    let mut syncer = two_key_node(config_with_a_two_key_account());
    syncer.set_proof_verifier(Box::new(HashingVerifier));
    let peer = pool_peer(&mut syncer, 3);
    deliver(&mut syncer, peer, &signed_by(6, account_body(5)));
    let other = transaction(2, 0, 1, 3, 10);
    let side = block_on(genesis, &[&by_second_key, &other], 1);
    announce(&mut syncer, peer, &side);
    syncer.handle_message(
        peer,
        Message::Txs(TxsReply {
            txs: vec![by_second_key.clone()],
            not_found: vec![other.tx_hash(TEST_NETWORK)],
        }),
        NOW,
    );
    syncer.drain_actions();
    assert!(syncer.pending.holds(tx_hash));
    assert!(syncer.pending.contains(side.hash()));
    assert!(!syncer.storage.has_tx(tx_hash));

    // The interval proves the first key's signature.
    let first = connect_with_work(&mut syncer, LISTER.0, true, lister.head().total_work);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_held_as_body(&syncer, &by_first_key, genesis);
    assert!(!syncer.storage.has_entry(&second_entry));

    // Completing the pending block stores the second entry beside the first.
    deliver_listed(&mut syncer, peer, &other);
    assert!(syncer.storage.header(side.hash()).is_some());
    assert!(!syncer.pending.holds(tx_hash));
    assert_eq!(syncer.storage.listed_tx(&first_entry), None);
    assert_eq!(syncer.storage.proven_by(&first_entry), Some(genesis));
    assert_eq!(syncer.storage.tx_body(tx_hash), Some(by_first_key.body));
    assert_eq!(
        syncer.storage.listed_tx(&second_entry),
        Some(by_second_key.clone())
    );
    assert_eq!(syncer.storage.tx(tx_hash), Some(by_second_key));
    assert_eq!(syncer.head(), lister.head());
}

// Ranges that pass one reply before the end of the lister's chain proof.

/// The lister with its four ranges under one chain proof, at its head. Each of the first three
/// counts the entries of a whole reply: no two of them fit one, so the lister sends each without
/// the proof.
fn lister_whose_ranges_pass_one_reply() -> (TestNode, Vec<BlockHash>, Vec<Transaction>) {
    let (mut lister, hashes, txs) = lister();
    let digests = four_digests(&txs);
    let at_6 = digests[1..]
        .iter()
        .fold(digests[0], |output, digest| fold(output, *digest));
    let ranges = [1, 3, 4, 6];
    let whole = listing(&hashes, &ranges, at_6);
    assert_eq!(lister.extend_proven_chain(hashes[0], &whole), Ok(()));
    for after_height in [0, 1, 3] {
        let range = stored_range(&lister, &hashes, after_height).unwrap();
        lister.storage.write(vec![WriteOp::PutProvenRange {
            range: ProvenRange {
                num_entries: MAX_INTERVAL_ENTRIES,
                ..range
            },
        }]);
    }
    (lister, hashes, txs)
}

/// A new node that asked `lister` for its ranges, was sent the first without a proof and
/// asks for the digests: with that request, not yet delivered.
fn syncer_asking_for_digests(lister: &mut TestNode) -> (TestNode, Vec<Action>) {
    let (mut syncer, first) = syncer_meeting(lister);
    for message in sent_to_lister(&first) {
        lister.handle_message(SYNCER, message, NOW);
    }
    for reply in messages_to(&lister.drain_actions(), SYNCER) {
        syncer.handle_message(LISTER, reply, NOW);
    }
    let actions = syncer.drain_actions();
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetRangeDigests"]);
    (syncer, actions)
}

/// Asserts that the syncing node wrote nothing of an interval and syncs none.
fn assert_nothing_written(syncer: &TestNode) {
    assert_eq!(syncer.head().height, Height(0));
    assert_eq!(syncer.storage.num_txs(), 0);
    assert_eq!(syncer.storage.num_block_undos(), 0);
    assert_eq!(balance(syncer, 1), FUNDS);
    assert_eq!(syncer.storage.chain_proof(), None);
    assert_eq!(syncer.proven_head().end_height, Height(0));
}

#[test]
fn a_new_node_syncs_ranges_that_pass_one_reply_under_one_proof_it_verifies_first() {
    let (mut lister, hashes, txs) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, first) = syncer_meeting(&lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);

    // The first range comes without a proof, so the node asks for the digests of the ranges
    // up to the lister's proof, once, and verifies the proof before it fetches a block.
    assert_eq!(
        &exchange.asked[..3],
        ["GetProvenRanges", "GetRangeDigests", "GetHeaders"]
    );
    assert_eq!(count(&exchange.asked, "GetRangeDigests"), 1);
    // Then an interval per reply of the lister's, four in all, each written as it completes.
    assert_eq!(count(&exchange.asked, "GetProvenRanges"), 4);
    assert_eq!(count(&exchange.asked, "GetBodies"), 4);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    assert_eq!(syncer.metrics().intervals_committed, 4);
    assert_eq!(syncer.metrics().signatures_verified, 0);
    assert_eq!(syncer.head(), lister.head());
    assert!(syncer.is_synced());
    assert_held_as_body(&syncer, &txs[0], hashes[0]);
    assert_held_as_body(&syncer, &txs[2], hashes[1]);
    assert_held_as_body(&syncer, &txs[3], hashes[3]);
    assert_held_as_body(&syncer, &txs[4], hashes[4]);
    for seed in [1, 2, 3] {
        assert_eq!(
            balance(&syncer, seed),
            balance(&lister, seed),
            "account {seed}"
        );
    }

    // Its proven chain ends at the lister's proof, which it holds, over the same ranges.
    let chain_proof = lister.storage.chain_proof().unwrap();
    assert_eq!(syncer.storage.chain_proof(), Some(chain_proof.clone()));
    assert_eq!(syncer.proven_end_proof(), ProvenEndProof::Held(chain_proof));
    assert_eq!(syncer.proven_head().end, hashes[6]);
    for after_height in [0, 1, 3, 4] {
        assert_eq!(
            stored_range(&syncer, &hashes, after_height).map(|range| (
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
}

#[test]
fn the_proof_of_an_interval_s_digests_is_awaited_with_no_deadline_and_no_block_is_asked_for_before()
{
    let (mut lister, hashes, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, first) = syncer_meeting(&lister);
    let before_the_verdict =
        exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
    assert_eq!(before_the_verdict.disconnected, vec![]);
    assert_eq!(
        before_the_verdict.asked,
        vec!["GetProvenRanges", "GetRangeDigests"]
    );
    let [check] = before_the_verdict.unchecked_proofs[..] else {
        panic!(
            "one proof to verify, got {:?}",
            before_the_verdict.unchecked_proofs
        );
    };
    // The peer owes nothing while the proof is verified: no deadline passes.
    syncer.tick(NOW + 1_000);
    assert_eq!(syncer.drain_actions(), vec![]);
    assert!(!syncer.is_synced());
    assert_nothing_written(&syncer);

    // With the proof verified the node fetches the first interval, and the rest after it.
    assert_eq!(syncer.on_proof_verdict(check, true, NOW + 1_000), None);
    let actions = syncer.drain_actions();
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    let exchange = exchange(&mut syncer, &mut lister, actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head().hash, hashes[6]);
    assert_eq!(syncer.proven_head().end, hashes[6]);
}

#[test]
fn the_verdict_of_an_interval_s_digests_whose_peer_left_keeps_no_proof_and_fetches_nothing() {
    for verifies in [true, false] {
        let (mut lister, _, _) = lister_whose_ranges_pass_one_reply();
        let (mut syncer, first) =
            meet_lister(node_with(with_producer(funded(&FUNDED_ACCOUNTS))), &lister);
        let exchange = exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
        let [check] = exchange.unchecked_proofs[..] else {
            panic!("one proof to verify, got {:?}", exchange.unchecked_proofs);
        };
        // The ranges under the proof were that peer's to give.
        syncer.peer_disconnected(LISTER, NOW);
        assert_eq!(syncer.drain_actions(), vec![]);
        assert!(!syncer.is_synced());
        // A miner asks for work, which the node gives once it no longer syncs.
        assert!(syncer.request_template(NOW).is_none());
        assert_eq!(syncer.on_proof_verdict(check, verifies, NOW), None);
        assert_eq!(syncer.drain_actions(), vec![], "verifies: {verifies}");
        assert!(syncer.is_synced());
        assert!(syncer.template().is_some(), "verifies: {verifies}");
        let metrics = syncer.metrics();
        assert_eq!(
            (metrics.intervals_abandoned, metrics.intervals_faulted),
            if verifies { (1, 0) } else { (0, 1) }
        );
        assert_eq!(
            syncer.proven_end_proof(),
            ProvenEndProof::NotHeld,
            "verifies: {verifies}"
        );
        assert_nothing_written(&syncer);
    }
}

#[test]
fn no_interval_starts_before_the_verdict_of_the_digests_of_a_peer_that_left() {
    for verifies in [true, false] {
        let (mut lister, hashes, _) = lister_whose_ranges_pass_one_reply();
        let (mut syncer, first) = syncer_meeting(&lister);
        let exchange = exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
        let [check] = exchange.unchecked_proofs[..] else {
            panic!("one proof to verify, got {:?}", exchange.unchecked_proofs);
        };
        let second = PeerId(2);
        let actions = connect_with_work(&mut syncer, second.0, true, lister.head().total_work);
        assert_eq!(kinds_sent_to(&actions, second), vec!["Handshake"]);

        syncer.peer_disconnected(LISTER, NOW);
        syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
        assert_eq!(syncer.drain_actions(), vec![]);

        // With the verdict, whichever it is, the peer that waited is asked for an interval.
        let verdict_at = NOW + INTERVAL_REPLY_TIMEOUT_SECS;
        assert_eq!(syncer.on_proof_verdict(check, verifies, verdict_at), None);
        let actions = syncer.drain_actions();
        assert_eq!(
            messages_to(&actions, second),
            vec![Message::GetProvenRanges(hashes[0])],
            "verifies: {verifies}"
        );
        assert_eq!(disconnects(&actions), vec![]);
    }
}

#[test]
fn an_interval_listed_past_the_end_of_its_proof_ahead_is_synced_up_to_that_end() {
    let (mut lister, hashes, txs) = lister_whose_ranges_pass_one_reply();
    let digests = four_digests(&txs);
    let (mut syncer, _) = syncer_meeting(&lister);
    // The peer lists two ranges without a proof, and its digests come with a proof that
    // ends at the first of them.
    let two_ranges = range_ends_at(&hashes, &[1, 3]);
    syncer.handle_message(
        LISTER,
        Message::ProvenRanges(ProvenRangesReply::WithoutProof(
            ListedRanges::new(two_ranges).unwrap(),
        )),
        NOW,
    );
    assert_eq!(
        kinds_sent_to_lister(&syncer.drain_actions()),
        vec!["GetRangeDigests"]
    );
    let to_height_1 = DigestListing::new(
        vec![digests[0]],
        FORMAT,
        ProofBytes::new(digests[0].0.to_vec()).unwrap(),
    )
    .unwrap();
    syncer.handle_message(
        LISTER,
        Message::RangeDigests(RangeDigestsReply::Digests(to_height_1)),
        NOW,
    );
    let actions = actions_with_proofs_checked(&mut syncer);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);

    // The first interval is the one range the proof covers, written with that proof at its
    // end. The ranges after it come under the lister's own chain proof, whose digests the node
    // asks for once.
    let exchange = exchange(&mut syncer, &mut lister, actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(count(&exchange.asked, "GetRangeDigests"), 1);
    assert_eq!(syncer.metrics().intervals_committed, 4);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.storage.chain_proof(), lister.storage.chain_proof());
}

/// Has the two nodes exchange messages until the syncer commits its first interval. After
/// each reply the syncer handled, `after_reply` has it do more and returns the actions of
/// that. Returns the syncer's actions on the last replies.
fn exchange_until_an_interval_is_committed(
    syncer: &mut TestNode,
    lister: &mut TestNode,
    mut actions: Vec<Action>,
    mut after_reply: impl FnMut(&mut TestNode) -> Vec<Action>,
) -> Vec<Action> {
    while syncer.metrics().intervals_committed == 0 {
        let to_lister = sent_to_lister(&actions);
        assert!(
            !to_lister.is_empty(),
            "the sync stopped before an interval was committed"
        );
        actions = Vec::new();
        for message in to_lister {
            lister.handle_message(SYNCER, message, NOW);
            for reply in messages_to(&lister.drain_actions(), SYNCER) {
                syncer.handle_message(LISTER, reply, NOW);
                actions.extend(actions_with_proofs_checked(syncer));
                actions.extend(after_reply(syncer));
            }
        }
    }
    actions
}

#[test]
fn a_peer_that_lists_no_next_interval_under_its_proof_ahead_stalls_that_proof() {
    let (mut lister, hashes, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, actions) = syncer_asking_for_digests(&mut lister);
    let actions =
        exchange_until_an_interval_is_committed(&mut syncer, &mut lister, actions, |_| Vec::new());
    assert_eq!(syncer.proven_head().end, hashes[1]);
    assert_eq!(syncer.proven_end_proof(), ProvenEndProof::Ahead);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetProvenRanges"]);

    // Asked for the next interval, the peer lists nothing: it gives no range under the proof,
    // and a prover waits for that proof no longer.
    syncer.handle_message(
        LISTER,
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        NOW,
    );
    assert_eq!(disconnects(&syncer.drain_actions()), vec![]);
    assert_eq!(syncer.metrics().intervals_declined, 1);
    assert_eq!(syncer.proven_end_proof(), ProvenEndProof::NotHeld);
    assert_eq!(syncer.proven_head().end, hashes[1]);
}

#[test]
fn an_answer_a_peer_owes_from_before_does_not_stall_the_proof_ahead_of_its_interval() {
    let (mut lister, hashes, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, actions) = syncer_asking_for_digests(&mut lister);
    // The peer let an earlier request for ranges pass its deadline and has not answered it.
    syncer
        .proven_ranges_unanswered
        .insert(LISTER, ProvenChainPart::Ranges);
    // The sync asks the peer by its own requests, so on each tick the proof ahead stays one
    // the node waits for, and the interval is committed under it.
    let mut num_ticks = 0;
    exchange_until_an_interval_is_committed(&mut syncer, &mut lister, actions, |syncer| {
        syncer.tick(NOW);
        num_ticks += 1;
        assert_eq!(syncer.proven_end_proof(), ProvenEndProof::Ahead);
        syncer.drain_actions()
    });
    // A tick after each reply of the peer: its digests, whose proof verifies, then the
    // headers and the transaction hashes of the interval, and its transactions, which commit
    // it.
    assert_eq!(num_ticks, 4);
    assert_eq!(syncer.metrics().intervals_declined, 0);
    assert_eq!(syncer.proven_head().end, hashes[1]);
}

#[test]
fn digests_whose_proof_does_not_verify_disconnect_the_interval_s_peer_and_nothing_is_written() {
    let (mut lister, _, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, first) = syncer_meeting(&lister);
    let exchange = exchange_draining(&mut syncer, &mut lister, first, TestNode::drain_actions);
    let [check] = exchange.unchecked_proofs[..] else {
        panic!("one proof to verify, got {:?}", exchange.unchecked_proofs);
    };
    assert_eq!(syncer.on_proof_verdict(check, false, NOW), None);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(
            LISTER,
            DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::ProofRejected)
        )]
    );
    assert_eq!(syncer.metrics().intervals_faulted, 1);
    assert_nothing_written(&syncer);
    assert!(syncer.is_synced());
}

#[test]
fn an_interval_that_is_not_the_range_of_its_digest_is_discarded_and_its_peer_disconnected() {
    let (mut lister, _, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, _) = syncer_asking_for_digests(&mut lister);
    // Digests of other ranges than the lister then serves, under a proof that verifies with
    // them: the node goes on to fetch the first range.
    let other_digests = [ProofOutput([7; 32]), ProofOutput([8; 32])];
    let output = fold(other_digests[0], other_digests[1]);
    let digest_listing = DigestListing::new(
        other_digests.to_vec(),
        FORMAT,
        ProofBytes::new(output.0.to_vec()).unwrap(),
    )
    .unwrap();
    syncer.handle_message(
        LISTER,
        Message::RangeDigests(RangeDigestsReply::Digests(digest_listing)),
        NOW,
    );
    let actions = actions_with_proofs_checked(&mut syncer);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    let exchange = exchange(&mut syncer, &mut lister, actions);
    // The range the blocks make is not the one the first digest names: the peer's fault,
    // found before anything is written.
    assert_eq!(
        exchange.disconnected,
        vec![(
            LISTER,
            DisconnectReason::InvalidProvenRanges(ExtendProvenChainError::NotTheDigestSent {
                index: 0
            })
        )]
    );
    assert_eq!(count(&exchange.asked, "GetBodies"), 1);
    assert_eq!(syncer.metrics().intervals_faulted, 1);
    assert_nothing_written(&syncer);
    assert!(syncer.is_synced());
}

#[test]
fn a_peer_that_sends_ranges_without_a_proof_and_then_no_digests_in_time_is_disconnected() {
    let (mut lister, _, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, _) = syncer_asking_for_digests(&mut lister);
    // The digests are a bulk reply: just before its deadline the node still waits.
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS - 1);
    assert_eq!(syncer.drain_actions(), vec![]);
    syncer.tick(NOW + INTERVAL_REPLY_TIMEOUT_SECS);
    assert_eq!(
        disconnects(&syncer.drain_actions()),
        vec![(LISTER, DisconnectReason::SyncRequestTimedOut)]
    );
    assert_eq!(syncer.metrics().intervals_faulted, 1);
    assert_nothing_written(&syncer);
    assert!(syncer.is_synced());
}

#[test]
fn a_peer_with_no_digests_to_give_declines_the_interval_and_is_synced_from_by_signatures() {
    let (mut lister, _, _) = lister_whose_ranges_pass_one_reply();
    let (mut syncer, _) = syncer_asking_for_digests(&mut lister);
    // More ranges lie before the end of its chain proof than a reply has digests: no fault of
    // its own.
    syncer.handle_message(
        LISTER,
        Message::RangeDigests(RangeDigestsReply::Nothing),
        NOW,
    );
    let actions = syncer.drain_actions();
    assert_eq!(disconnects(&actions), vec![]);
    assert_eq!(kinds_sent_to_lister(&actions), vec!["GetHeaders"]);
    assert_eq!(syncer.metrics().intervals_declined, 1);
    let exchange = exchange(&mut syncer, &mut lister, actions);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(count(&exchange.asked, "GetRangeDigests"), 0);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.metrics().signatures_verified, 5);
    assert_eq!(syncer.proven_head().end_height, Height(0));
}

#[test]
fn a_new_node_syncs_from_proofs_a_chain_of_more_blocks_than_one_interval_holds() {
    // Two ranges, each ending at a block with a payment, the only ones of the chain: the first
    // spans as many blocks as an interval may, and the second is one block more.
    let max_blocks = u64::try_from(MAX_INTERVAL_BLOCKS).unwrap();
    let config = NodeConfig {
        // The blocks are a second apart, from the time both nodes read.
        max_future_timestamp_secs: max_blocks + 1,
        ..funded(&FUNDED_ACCOUNTS)
    };
    let mut lister = node_with(config.clone());
    lister.set_proof_verifier(Box::new(HashingVerifier));
    let producer = pool_peer(&mut lister, 1);
    let payments = [transaction(1, 0, 1, 2, 10), transaction(3, 0, 1, 2, 10)];
    let payment_heights = [max_blocks, max_blocks + 1];
    let mut hashes = vec![lister.head().hash];
    for height in 1..=max_blocks + 1 {
        let block_txs: Vec<&Transaction> = payment_heights
            .iter()
            .zip(&payments)
            .filter(|(payment_height, _)| **payment_height == height)
            .map(|(_, payment)| payment)
            .collect();
        for payment in &block_txs {
            deliver(&mut lister, producer, payment);
        }
        let block = block_on(*hashes.last().unwrap(), &block_txs, height);
        announce(&mut lister, producer, &block);
        assert_eq!(lister.head().hash, block.hash(), "block {height}");
        hashes.push(block.hash());
    }
    let [first_digest, second_digest] = payments.each_ref().map(|payment| digest(&[payment]));
    let whole = listing(&hashes, &payment_heights, fold(first_digest, second_digest));
    assert_eq!(lister.extend_proven_chain(hashes[0], &whole), Ok(()));
    pool_peer(&mut lister, SYNCER.0);
    lister.drain_actions();

    let (mut syncer, first) = meet_lister(node_with(config), &lister);
    let exchange = exchange(&mut syncer, &mut lister, first);
    assert_eq!(exchange.disconnected, vec![]);
    assert_eq!(syncer.head(), lister.head());
    assert_eq!(syncer.metrics().intervals_committed, 2);
    assert_eq!(syncer.metrics().signatures_verified, 0);
    assert_eq!(count(&exchange.asked, "GetRangeDigests"), 1);
    assert_eq!(count(&exchange.asked, "GetTxs"), 0);
    assert_eq!(syncer.storage.chain_proof(), lister.storage.chain_proof());
}
