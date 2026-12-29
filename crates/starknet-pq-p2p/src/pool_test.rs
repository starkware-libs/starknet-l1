use super::*;
use crate::transaction::test_support::{address, body};
use starknet_pq_ledger_core::RoleLists;

fn tx_hash(byte: u8) -> TxHash {
    TxHash::from([byte; 32])
}

fn entry(sender: u8, price: u128, size_bytes: usize, first_seen: u64) -> PoolEntry {
    PoolEntry {
        transaction: Transaction {
            body: body(sender, 0, price, 9, 1),
            authorization: RoleLists::from_single_signers(None, None),
        },
        size_bytes,
        first_seen,
        checked_bid: None,
    }
}

#[test]
fn insert_and_remove_keep_the_indexes() {
    let mut pool = TxPool::new(1_000);
    assert!(pool.is_empty());
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    pool.insert(tx_hash(2), entry(2, 7, 100, 0));
    assert_eq!(pool.len(), 2);
    assert!(pool.contains(tx_hash(1)));
    assert_eq!(pool.of_sender(address(1)), Some(tx_hash(1)));
    assert_eq!(pool.of_sender(address(3)), None);
    assert_eq!(
        pool.get(tx_hash(2)).unwrap().transaction.body.price,
        GasPrice(7)
    );
    // The same transaction again is a no-op.
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    assert_eq!(pool.len(), 2);
    assert_eq!(
        pool.remove(tx_hash(1)).unwrap().transaction.body.price,
        GasPrice(5)
    );
    assert_eq!(pool.of_sender(address(1)), None);
    assert_eq!(pool.remove(tx_hash(1)), None);
    assert_eq!(pool.len(), 1);
}

#[test]
fn the_pool_bytes_are_the_sum_of_what_it_holds() {
    let mut pool = TxPool::new(1_000);
    assert_eq!(pool.bytes(), 0);
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    pool.insert(tx_hash(2), entry(2, 7, 30, 0));
    assert_eq!(pool.bytes(), 130);
    // The same transaction again is a no-op.
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    assert_eq!(pool.bytes(), 130);
    pool.remove(tx_hash(1)).unwrap();
    assert_eq!(pool.bytes(), 30);
    pool.evict(tx_hash(2)).unwrap();
    assert_eq!(pool.bytes(), 0);
}

#[test]
#[should_panic(expected = "one transaction per sender")]
fn a_second_transaction_of_a_sender_is_refused() {
    let mut pool = TxPool::new(1_000);
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    pool.insert(tx_hash(2), entry(1, 9, 100, 0));
}

#[test]
fn replacement_checks_the_byte_limit_without_eviction() {
    let mut pool = TxPool::new(300);
    pool.insert(tx_hash(1), entry(1, 1, 100, 0));
    pool.insert(tx_hash(2), entry(2, 2, 100, 0));
    assert!(pool.fits_replacement(tx_hash(1), 200));
    assert!(!pool.fits_replacement(tx_hash(1), 201));
    assert!(!pool.fits_replacement(tx_hash(1), usize::MAX));
}

#[test]
fn room_is_made_by_evicting_strictly_lower_prices_only() {
    let mut pool = TxPool::new(200);
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    assert_eq!(pool.select_to_evict(100, GasPrice(1)), Some(vec![]));
    pool.insert(tx_hash(2), entry(2, 7, 100, 0));
    // Only a higher price can evict the lowest bid when the pool is full.
    assert_eq!(
        pool.select_to_evict(100, GasPrice(6)),
        Some(vec![tx_hash(1)])
    );
    assert_eq!(pool.select_to_evict(100, GasPrice(5)), None);
    assert_eq!(pool.select_to_evict(100, GasPrice(4)), None);
    assert_eq!(
        pool.evict(tx_hash(1)).unwrap().transaction.body.price,
        GasPrice(5)
    );
    assert_eq!(pool.last_evicted_price(), Some(GasPrice(5)));
    pool.insert(tx_hash(3), entry(3, 6, 100, 0));
    // The bid is below the last evicted price.
    assert_eq!(pool.select_to_evict(100, GasPrice(4)), None);
    // The pool clears the eviction price only when it has room again.
    pool.clear_eviction_price_if_room();
    assert_eq!(pool.last_evicted_price(), Some(GasPrice(5)));
    pool.remove(tx_hash(3));
    pool.clear_eviction_price_if_room();
    assert_eq!(pool.last_evicted_price(), None);
}

#[test]
fn senders_are_listed() {
    let mut pool = TxPool::new(1_000);
    pool.insert(tx_hash(1), entry(1, 5, 100, 0));
    pool.insert(tx_hash(2), entry(2, 5, 100, 0));
    let mut senders: Vec<Address> = pool.senders().collect();
    senders.sort();
    let mut expected = vec![address(1), address(2)];
    expected.sort();
    assert_eq!(senders, expected);
}

#[test]
fn a_block_takes_by_price_then_age_then_hash_and_eviction_starts_at_the_other_end() {
    let mut pool = TxPool::new(500);
    pool.insert(tx_hash(1), entry(1, 5, 100, 10));
    pool.insert(tx_hash(2), entry(2, 9, 100, 10));
    pool.insert(tx_hash(3), entry(3, 9, 100, 5));
    pool.insert(tx_hash(4), entry(4, 5, 100, 20));
    pool.insert(tx_hash(5), entry(5, 5, 100, 10));
    let in_block_order: Vec<TxHash> = pool.in_block_order().map(|(tx_hash, _)| tx_hash).collect();
    assert_eq!(in_block_order, [3, 2, 1, 5, 4].map(tx_hash));
    assert_eq!(
        pool.select_to_evict(300, GasPrice(6)),
        Some([4, 5, 1].map(tx_hash).to_vec())
    );
}

#[test]
fn room_by_bytes_may_take_several_evictions() {
    let mut pool = TxPool::new(300);
    pool.insert(tx_hash(1), entry(1, 1, 100, 0));
    pool.insert(tx_hash(2), entry(2, 2, 100, 0));
    pool.insert(tx_hash(3), entry(3, 9, 100, 0));
    assert_eq!(
        pool.select_to_evict(200, GasPrice(5)),
        Some(vec![tx_hash(1), tx_hash(2)])
    );
    // Too large to fit without evicting a transaction that pays more.
    assert_eq!(pool.select_to_evict(300, GasPrice(5)), None);
    // Larger than the pool itself.
    assert_eq!(pool.select_to_evict(301, GasPrice(100)), None);
}

#[test]
fn first_seen_before_excludes_the_cutoff() {
    let mut pool = TxPool::new(1_000);
    pool.insert(tx_hash(1), entry(1, 5, 100, 10));
    pool.insert(tx_hash(2), entry(2, 5, 100, 20));
    assert_eq!(pool.first_seen_before(20), vec![tx_hash(1)]);
    assert_eq!(pool.first_seen_before(21), vec![tx_hash(1), tx_hash(2)]);
}
