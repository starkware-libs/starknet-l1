//! The transaction pool (design §5.2): the transactions that are valid on the head's state, at
//! most one per sender, which are the only candidates for the block the node builds.
//!
//! The node validates transactions against the head (design §4.4). The pool keeps the signed
//! copies in memory, enforces its size limits and orders them by price.

use core::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use starknet_pq_ledger_core::{Address, BlockHash, GasPrice, TxHash};

use crate::pool_replacement::ReplacementBid;
use crate::transaction::Transaction;
use crate::tx_list_entry::TxListEntry;

/// What the pool keeps per transaction (design §5.2, `PoolEntry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolEntry {
    pub transaction: Transaction,
    /// Encoded size of the transaction with its authorization.
    pub size_bytes: usize,
    /// Seconds since the Unix epoch.
    pub first_seen: u64,
    /// Last comparison of this pooled transaction at a head. Only filled on competition.
    pub(crate) checked_bid: Option<CheckedBid>,
}

/// An incumbent can become invalid while still pooled, for example at policy activation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckedBid {
    pub head: BlockHash,
    /// A stale incumbent yields to any valid offer.
    pub bid: Option<ReplacementBid>,
}

/// The pool's size limits (design §5.5: values provisional).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolLimits {
    pub max_txs: usize,
    pub max_bytes: usize,
}

/// Price, then first seen and hash: at one price the newest is the lowest.
type PriceKey = (GasPrice, Reverse<(u64, TxHash)>);

/// The pool and its indexes (design §5.2: `pool`, `by_sender`, `by_price`).
#[derive(Debug)]
pub struct TxPool {
    limits: PoolLimits,
    entries: HashMap<TxHash, PoolEntry>,
    by_sender: HashMap<Address, TxHash>,
    /// The reverse of the order a block takes them in ([`Self::in_block_order`]): the first is
    /// evicted first.
    by_price: BTreeSet<PriceKey>,
    bytes: usize,
    last_evicted: Option<GasPrice>,
}

impl TxPool {
    pub fn new(limits: PoolLimits) -> Self {
        Self {
            limits,
            entries: HashMap::new(),
            by_sender: HashMap::new(),
            by_price: BTreeSet::new(),
            bytes: 0,
            last_evicted: None,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes of the pool's transactions, as encoded: what `max_bytes` limits.
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn contains(&self, tx_hash: TxHash) -> bool {
        self.entries.contains_key(&tx_hash)
    }

    pub fn get(&self, tx_hash: TxHash) -> Option<&PoolEntry> {
        self.entries.get(&tx_hash)
    }

    pub(crate) fn transaction(&self, tx_hash: TxHash) -> Option<&Transaction> {
        self.get(tx_hash).map(|entry| &entry.transaction)
    }

    pub(crate) fn listed_copy(&self, entry: &TxListEntry) -> Option<&Transaction> {
        self.transaction(entry.tx_hash)
            .filter(|tx| tx.authorization.signers() == entry.keys)
    }

    /// The sender's pool transaction, if it has one.
    pub fn of_sender(&self, sender: Address) -> Option<TxHash> {
        self.by_sender.get(&sender).copied()
    }

    /// Every sender with a pool transaction, in no particular order.
    pub fn senders(&self) -> impl Iterator<Item = Address> + '_ {
        self.by_sender.keys().copied()
    }

    /// Cache only the incumbent's bid, never a competing offer.
    pub(crate) fn record_bid(&mut self, tx_hash: TxHash, checked: CheckedBid) {
        self.entries
            .get_mut(&tx_hash)
            .expect("pooled incumbent")
            .checked_bid = Some(checked);
    }

    /// Every transaction in the order a block takes them (design §6.2): by highest price, then
    /// earliest seen, then lowest hash.
    pub(crate) fn in_block_order(&self) -> impl Iterator<Item = (TxHash, &PoolEntry)> {
        self.by_price
            .iter()
            .rev()
            .map(|(_, Reverse((_, tx_hash)))| (*tx_hash, &self.entries[tx_hash]))
    }

    /// Price of the last transaction evicted for lack of room.
    pub const fn last_evicted_price(&self) -> Option<GasPrice> {
        self.last_evicted
    }

    /// A replacement must fit without evicting any other sender.
    pub(crate) fn fits_replacement(&self, incumbent: TxHash, size_bytes: usize) -> bool {
        self.bytes
            .checked_sub(self.entries[&incumbent].size_bytes)
            .expect("pool bytes include the sender's entry")
            .checked_add(size_bytes)
            .is_some_and(|total| total <= self.limits.max_bytes)
    }

    /// Hashes to evict, lowest bid first, for a transaction with encoded length `size_bytes`
    /// in bytes and signed `price` per gas (design §4.4 step 5). Empty if it already fits.
    /// Returns `None` if it exceeds the pool limits on its own. When eviction is needed,
    /// also returns `None` if `price` is below the last evicted price or making room would
    /// evict an equal or higher bid.
    pub fn room_for(&self, size_bytes: usize, price: GasPrice) -> Option<Vec<TxHash>> {
        let mut count = self.entries.len().saturating_add(1);
        let mut bytes = self.bytes.saturating_add(size_bytes);
        if count <= self.limits.max_txs && bytes <= self.limits.max_bytes {
            return Some(Vec::new());
        }
        if self
            .last_evicted_price()
            .is_some_and(|evicted| price < evicted)
        {
            return None;
        }
        let mut evict = Vec::new();
        for (lowest_price, Reverse((_, tx_hash))) in &self.by_price {
            if count <= self.limits.max_txs && bytes <= self.limits.max_bytes {
                break;
            }
            if *lowest_price >= price {
                return None;
            }
            count -= 1;
            bytes = bytes.saturating_sub(self.entries[tx_hash].size_bytes);
            evict.push(*tx_hash);
        }
        (count <= self.limits.max_txs && bytes <= self.limits.max_bytes).then_some(evict)
    }

    /// Adds a transaction.
    ///
    /// # Panics
    ///
    /// If the sender already has a pool transaction: the caller replaces it first.
    pub fn insert(&mut self, tx_hash: TxHash, entry: PoolEntry) {
        let previous = self.by_sender.insert(entry.transaction.sender(), tx_hash);
        assert!(
            previous.is_none() || previous == Some(tx_hash),
            "pool: one transaction per sender"
        );
        if previous.is_some() {
            return;
        }
        self.by_price.insert(price_key(tx_hash, &entry));
        self.bytes = self.bytes.saturating_add(entry.size_bytes);
        self.entries.insert(tx_hash, entry);
    }

    pub fn remove(&mut self, tx_hash: TxHash) -> Option<PoolEntry> {
        let entry = self.entries.remove(&tx_hash)?;
        self.by_sender.remove(&entry.transaction.sender());
        self.by_price.remove(&price_key(tx_hash, &entry));
        self.bytes = self.bytes.saturating_sub(entry.size_bytes);
        Some(entry)
    }

    /// Removes `tx_hash` for lack of room and remembers its price
    /// (design §5.3 E7).
    pub fn evict(&mut self, tx_hash: TxHash) -> Option<PoolEntry> {
        let entry = self.remove(tx_hash)?;
        self.last_evicted = Some(entry.transaction.body.price);
        Some(entry)
    }

    /// Forgets `last_evicted_price` once the pool is below its limits again (design
    /// §5.3 E6).
    pub fn clear_eviction_price_if_room(&mut self) {
        if self.entries.len() < self.limits.max_txs && self.bytes < self.limits.max_bytes {
            self.last_evicted = None;
        }
    }

    /// Transactions first seen before `cutoff` (seconds since the Unix epoch), in hash order.
    pub fn first_seen_before(&self, cutoff: u64) -> Vec<TxHash> {
        let mut old: Vec<TxHash> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.first_seen < cutoff)
            .map(|(tx_hash, _)| *tx_hash)
            .collect();
        old.sort();
        old
    }
}

fn price_key(tx_hash: TxHash, entry: &PoolEntry) -> PriceKey {
    (
        entry.transaction.body.price,
        Reverse((entry.first_seen, tx_hash)),
    )
}

#[cfg(test)]
#[path = "pool_test.rs"]
mod pool_test;
