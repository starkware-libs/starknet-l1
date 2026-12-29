use super::*;
use crate::block::test_support::{aux_pow, header};
use crate::transaction::test_support::TEST_NETWORK;
use crate::transaction::test_support::{body, signed_by, transaction};
use crate::tx_list_entry::listed_tx_hashes;
use crate::tx_list_entry::test_support::entry_of_hash;
use crate::tx_list_entry::test_support::keys;

fn block_hash(byte: u8) -> BlockHash {
    BlockHash::from([byte; 32])
}

fn tx_hash(byte: u8) -> TxHash {
    TxHash::from([byte; 32])
}

fn block(parent: BlockHash, missing: &[TxHash], received: u64, peer: u64) -> PendingBlock {
    block_listing(
        parent,
        missing.iter().copied().map(entry_of_hash).collect(),
        received,
        peer,
    )
}

/// A block that lists `tx_list` and misses every transaction of it.
fn block_listing(
    parent: BlockHash,
    tx_list: Vec<TxListEntry>,
    received: u64,
    peer: u64,
) -> PendingBlock {
    let header = header(parent, received);
    PendingBlock {
        header,
        aux_pow: Box::new(aux_pow(&header)),
        missing: tx_list.iter().map(|entry| entry.tx_hash).collect(),
        tx_list,
        height: Height(1),
        total_work: Work::from(1),
        announcers: vec![PeerId(peer)],
        first_received: received,
        txs_asked_at: received,
        origin: BlockOrigin::Announce,
    }
}

#[test]
fn listed_transactions_are_tracked_until_the_last_block_listing_them_leaves() {
    let mut pending = PendingBlocks::new();
    let first = block_hash(1);
    let second = block_hash(2);
    let mut shared = block(block_hash(0), &[tx_hash(1)], 10, 1);
    shared.tx_list.push(entry_of_hash(tx_hash(2)));
    shared.missing.clear();
    pending.insert(first, shared, false);
    pending.insert(second, block(block_hash(0), &[tx_hash(2)], 11, 1), false);
    assert!(pending.lists(tx_hash(1)));
    assert!(pending.lists(tx_hash(2)));
    assert!(!pending.lists(tx_hash(3)));

    pending.remove(first);
    assert!(!pending.lists(tx_hash(1)));
    assert!(pending.lists(tx_hash(2)));
    pending.remove(second);
    assert!(!pending.lists(tx_hash(2)));
    assert_eq!(pending.remove(second), None);
}

#[test]
fn tx_arrival_completes_blocks_that_miss_nothing_else() {
    let mut pending = PendingBlocks::new();
    let one_missing = block_hash(1);
    let two_missing = block_hash(2);
    pending.insert(
        one_missing,
        block(block_hash(0), &[tx_hash(1)], 10, 1),
        false,
    );
    pending.insert(
        two_missing,
        block(block_hash(0), &[tx_hash(1), tx_hash(2)], 11, 1),
        false,
    );
    assert_eq!(
        pending.waiting_on_tx(&entry_of_hash(tx_hash(1))),
        vec![one_missing, two_missing]
    );
    assert_eq!(
        pending.tx_arrived(&entry_of_hash(tx_hash(1))),
        vec![one_missing]
    );
    assert_eq!(pending.waiting_on_tx(&entry_of_hash(tx_hash(1))), vec![]);
    assert!(pending.get(one_missing).unwrap().missing.is_empty());
    assert_eq!(
        pending.tx_arrived(&entry_of_hash(tx_hash(2))),
        vec![two_missing]
    );
    assert_eq!(pending.tx_arrived(&entry_of_hash(tx_hash(9))), vec![]);
    assert_eq!(pending.len(), 2);
}

#[test]
fn remove_unregisters_every_wait() {
    let mut pending = PendingBlocks::new();
    let child = block_hash(2);
    pending.insert(child, block(block_hash(1), &[tx_hash(1)], 10, 1), true);
    assert_eq!(
        pending.with_descendants(block_hash(1)),
        vec![block_hash(1), child]
    );
    assert!(pending.remove(child).is_some());
    assert!(pending.remove(child).is_none());
    assert!(!pending.awaits(&entry_of_hash(tx_hash(1))));
    assert_eq!(pending.tx_arrived(&entry_of_hash(tx_hash(1))), vec![]);
    assert_eq!(pending.take_children(block_hash(1)), vec![]);
    assert!(pending.is_empty());
}

#[test]
fn children_are_released_once() {
    let mut pending = PendingBlocks::new();
    let parent = block_hash(1);
    let child_a = block_hash(2);
    let child_b = block_hash(3);
    pending.insert(child_a, block(parent, &[], 10, 1), true);
    pending.insert(child_b, block(parent, &[], 10, 1), true);
    assert_eq!(pending.take_children(parent), vec![child_a, child_b]);
    assert_eq!(pending.take_children(parent), vec![]);
}

#[test]
fn descendants_are_listed_parents_first() {
    let mut pending = PendingBlocks::new();
    pending.insert(block_hash(1), block(block_hash(0), &[], 10, 1), false);
    pending.insert(block_hash(2), block(block_hash(1), &[], 10, 1), true);
    pending.insert(block_hash(3), block(block_hash(2), &[], 10, 1), true);
    pending.insert(block_hash(4), block(block_hash(1), &[], 10, 2), true);
    assert_eq!(
        pending.with_descendants(block_hash(1)),
        vec![block_hash(1), block_hash(2), block_hash(4), block_hash(3)]
    );
    assert_eq!(pending.with_descendants(block_hash(3)), vec![block_hash(3)]);
    assert_eq!(pending.count_from(PeerId(1)), 3);
    assert_eq!(pending.count_from(PeerId(2)), 1);
}

#[test]
fn the_count_per_first_announcer_follows_inserts_removes_and_later_announcers() {
    let mut pending = PendingBlocks::new();
    assert_eq!(pending.count_from(PeerId(1)), 0);
    pending.insert(block_hash(1), block(block_hash(0), &[], 10, 1), false);
    pending.insert(block_hash(2), block(block_hash(0), &[], 10, 1), false);
    pending.insert(block_hash(3), block(block_hash(0), &[], 10, 2), false);
    // A block already pending is not counted twice.
    pending.insert(block_hash(1), block(block_hash(0), &[], 99, 2), false);
    assert_eq!(pending.count_from(PeerId(1)), 2);
    assert_eq!(pending.count_from(PeerId(2)), 1);

    // A later announcer of a block is a source for it, and is not counted for it.
    pending
        .get_mut(block_hash(1))
        .unwrap()
        .announcers
        .push(PeerId(2));
    assert_eq!(pending.count_from(PeerId(1)), 2);
    assert_eq!(pending.count_from(PeerId(2)), 1);

    assert!(pending.remove(block_hash(1)).is_some());
    assert!(pending.remove(block_hash(1)).is_none());
    // Removing a block moves the count of its first announcer alone: peer 2 announced it
    // later, and still has the block it announced first.
    assert_eq!(pending.count_from(PeerId(2)), 1);
    assert_eq!(pending.count_from(PeerId(1)), 1);
    assert!(pending.remove(block_hash(2)).is_some());
    assert_eq!(pending.count_from(PeerId(1)), 0);
    assert!(pending.remove(block_hash(3)).is_some());
    assert_eq!(pending.count_from(PeerId(2)), 0);
    assert!(pending.is_empty());
    // A peer with no pending block left has no entry: the map does not grow with the peers
    // the node has ever had.
    assert!(pending.num_first_announced.is_empty());

    // Counted again from nothing.
    pending.insert(block_hash(4), block(block_hash(0), &[], 10, 1), false);
    assert_eq!(pending.count_from(PeerId(1)), 1);
}

#[test]
fn received_before_and_duplicate_insert() {
    let mut pending = PendingBlocks::new();
    pending.insert(block_hash(1), block(block_hash(0), &[], 10, 1), false);
    pending.insert(block_hash(2), block(block_hash(0), &[], 20, 1), false);
    pending.insert(block_hash(1), block(block_hash(0), &[], 99, 1), false);
    assert_eq!(pending.get(block_hash(1)).unwrap().first_received, 10);
    assert_eq!(pending.received_before(20), vec![block_hash(1)]);
    assert_eq!(
        pending.received_before(21),
        vec![block_hash(1), block_hash(2)]
    );
    assert_eq!(pending.iter().count(), 2);
    assert!(pending.get_mut(block_hash(2)).is_some());
}

#[test]
fn a_transaction_is_held_only_while_a_pending_block_lists_it() {
    let (shared, own) = (transaction(1, 0, 2, 2, 5), transaction(2, 0, 2, 3, 5));
    let unlisted = transaction(3, 0, 2, 1, 5);
    let mut pending = PendingBlocks::new();
    let (first, second) = (block_hash(1), block_hash(2));
    pending.insert(
        first,
        block_listing(block_hash(0), entries(&[&shared, &own]), 10, 1),
        false,
    );
    pending.insert(
        second,
        block_listing(block_hash(0), entries(&[&shared]), 11, 1),
        false,
    );

    assert!(
        !pending.hold(unlisted.clone(), TEST_NETWORK),
        "no pending block lists it"
    );
    assert!(!pending.holds(unlisted.tx_hash(TEST_NETWORK)));
    assert!(pending.hold(shared.clone(), TEST_NETWORK));
    assert!(
        pending.hold(shared.clone(), TEST_NETWORK),
        "holding twice counts once"
    );
    assert!(pending.hold(own.clone(), TEST_NETWORK));
    assert_eq!(pending.held(shared.tx_hash(TEST_NETWORK)), Some(&shared));
    assert_eq!(pending.held_bytes(), size_bytes(&shared) + size_bytes(&own));

    // The first block goes: `own` is released, `shared` stays held for the second.
    let removed = pending.remove(first).unwrap();
    assert_eq!(
        listed_tx_hashes(&removed.tx_list),
        vec![shared.tx_hash(TEST_NETWORK), own.tx_hash(TEST_NETWORK)]
    );
    assert!(pending.holds(shared.tx_hash(TEST_NETWORK)));
    assert!(!pending.holds(own.tx_hash(TEST_NETWORK)));
    assert_eq!(pending.held_bytes(), size_bytes(&shared));

    // Taken by the tables: no longer held, and nothing left to release.
    let shared_entry = TxListEntry::of_transaction(&shared, TEST_NETWORK);
    assert_eq!(pending.unhold(&shared_entry), Some(shared.clone()));
    assert_eq!(pending.unhold(&shared_entry), None);
    assert_eq!(pending.held_bytes(), 0);
    assert!(pending.remove(second).is_some());
}

#[test]
fn the_forget_order_is_deepest_first_then_first_received_then_hash() {
    let mut pending = PendingBlocks::new();
    assert_eq!(pending.forget_order(), vec![]);
    let stored = block_hash(0);
    // Two chains on stored parents: 1 <- 2 <- 4, and 3 alone. Depths 0, 1, 2 and 0.
    pending.insert(block_hash(1), block(stored, &[], 10, 1), false);
    pending.insert(block_hash(2), block(block_hash(1), &[], 30, 1), true);
    pending.insert(block_hash(4), block(block_hash(2), &[], 5, 1), true);
    let mut synced = block(stored, &[], 20, 2);
    synced.origin = BlockOrigin::Sync;
    pending.insert(block_hash(3), synced, false);
    // Equally deep and received together: the lowest hash first.
    pending.insert(block_hash(5), block(stored, &[], 20, 1), false);
    assert_eq!(
        pending.forget_order(),
        vec![
            block_hash(4),
            block_hash(2),
            block_hash(1),
            block_hash(3),
            block_hash(5),
        ]
    );
    // The bottom of the chain goes: the rest is one block shallower, so 2 now sorts by when it
    // was received among the blocks on stored parents.
    pending.remove(block_hash(1));
    assert_eq!(
        pending.forget_order(),
        vec![block_hash(4), block_hash(3), block_hash(5), block_hash(2)]
    );
}

#[test]
fn a_block_lists_held_bytes_alone_or_shared_but_not_when_nothing_of_it_is_held() {
    let (shared, own, unheld) = (
        transaction(1, 0, 2, 2, 5),
        transaction(2, 0, 2, 3, 5),
        transaction(3, 0, 2, 1, 5),
    );
    let mut pending = PendingBlocks::new();
    let (with_own, with_shared, empty) = (block_hash(1), block_hash(2), block_hash(3));
    pending.insert(
        with_own,
        block_listing(block_hash(0), entries(&[&shared, &own]), 10, 1),
        false,
    );
    pending.insert(
        with_shared,
        block_listing(block_hash(0), entries(&[&shared]), 11, 1),
        false,
    );
    pending.insert(
        empty,
        block_listing(block_hash(0), entries(&[&unheld]), 12, 1),
        false,
    );
    assert!(pending.hold(shared.clone(), TEST_NETWORK));
    assert!(pending.hold(own.clone(), TEST_NETWORK));

    assert!(pending.lists_held(with_own));
    assert!(pending.lists_held(with_shared), "shared with another block");
    assert!(!pending.lists_held(empty), "nothing of it is held");
    assert!(!pending.lists_held(block_hash(9)), "not pending");
}

#[test]
fn test_a_copy_signed_by_other_keys_than_a_block_lists_completes_nothing() {
    let mut pending = PendingBlocks::new();
    let listed = entry_of_hash(tx_hash(1));
    let other_keys = TxListEntry {
        keys: keys(&[0xbb], &[]),
        ..listed
    };
    pending.insert(
        block_hash(1),
        block(block_hash(0), &[tx_hash(1)], 10, 1),
        false,
    );
    assert!(pending.lists_entry(&listed));
    assert!(!pending.lists_entry(&other_keys));
    assert!(pending.awaits(&listed));
    assert!(!pending.awaits(&other_keys));

    assert_eq!(pending.tx_arrived(&other_keys), vec![]);
    assert!(
        pending.misses(tx_hash(1)),
        "the block still misses its copy"
    );
    assert_eq!(
        pending.get(block_hash(1)).unwrap().missing,
        BTreeSet::from([tx_hash(1)])
    );
    assert_eq!(pending.tx_arrived(&listed), vec![block_hash(1)]);
    assert!(!pending.misses(tx_hash(1)));
    assert!(pending.lists(tx_hash(1)));
}

#[test]
fn blocks_listing_gives_the_blocks_of_the_exact_entry_in_hash_order() {
    let by_sender = signed_by(1, body(1, 0, 2, 2, 5));
    let by_other_key = signed_by(4, body(1, 0, 2, 2, 5));
    let mut pending = PendingBlocks::new();
    for (hash, listed) in [(3, &by_sender), (2, &by_other_key), (1, &by_sender)] {
        pending.insert(
            block_hash(hash),
            block_listing(block_hash(0), entries(&[listed]), 10, 1),
            false,
        );
    }
    let [sender_entry, other_entry] =
        [&by_sender, &by_other_key].map(|tx| TxListEntry::of_transaction(tx, TEST_NETWORK));

    assert_eq!(
        pending.blocks_listing(&sender_entry),
        vec![block_hash(1), block_hash(3)]
    );
    assert_eq!(pending.blocks_listing(&other_entry), vec![block_hash(2)]);
    pending.remove(block_hash(2));
    assert_eq!(pending.blocks_listing(&other_entry), vec![]);
}

#[test]
fn test_two_blocks_listing_one_transaction_under_other_keys_hold_a_copy_each() {
    let by_sender = signed_by(1, body(1, 0, 2, 2, 5));
    let by_other_key = signed_by(4, body(1, 0, 2, 2, 5));
    let tx_hash = by_sender.tx_hash(TEST_NETWORK);
    assert_eq!(
        by_other_key.tx_hash(TEST_NETWORK),
        tx_hash,
        "one body, so one hash"
    );
    let mut pending = PendingBlocks::new();
    let (first, second) = (block_hash(1), block_hash(2));
    pending.insert(
        first,
        block_listing(block_hash(0), entries(&[&by_sender]), 10, 1),
        false,
    );
    pending.insert(
        second,
        block_listing(block_hash(0), entries(&[&by_other_key]), 11, 1),
        false,
    );

    assert!(pending.hold(by_sender.clone(), TEST_NETWORK));
    assert_eq!(
        pending.tx_arrived(&TxListEntry::of_transaction(&by_sender, TEST_NETWORK)),
        vec![first]
    );
    assert!(
        pending.misses(tx_hash),
        "the second block lists the other copy"
    );
    assert!(pending.hold(by_other_key.clone(), TEST_NETWORK));
    assert_eq!(
        pending.tx_arrived(&TxListEntry::of_transaction(&by_other_key, TEST_NETWORK)),
        vec![second]
    );
    assert_eq!(
        pending.held_copies(tx_hash).collect::<Vec<_>>(),
        vec![&by_sender, &by_other_key]
    );
    assert_eq!(pending.held(tx_hash), Some(&by_sender));
    assert_eq!(
        pending.held_bytes(),
        size_bytes(&by_sender) + size_bytes(&by_other_key)
    );

    // The first block goes with its copy alone.
    assert!(pending.remove(first).is_some());
    assert_eq!(
        pending.held_copies(tx_hash).collect::<Vec<_>>(),
        vec![&by_other_key]
    );
    assert_eq!(pending.held_bytes(), size_bytes(&by_other_key));
    assert!(
        !pending.hold(by_sender, TEST_NETWORK),
        "no pending block lists its keys any more"
    );
}

/// The entries of `transactions` as signed.
fn entries(transactions: &[&Transaction]) -> Vec<TxListEntry> {
    transactions
        .iter()
        .map(|transaction| TxListEntry::of_transaction(transaction, TEST_NETWORK))
        .collect()
}
