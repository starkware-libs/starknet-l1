//! Pending blocks (design §4.5 step 7): blocks that passed the cheap checks but whose
//! stateless validation cannot finish yet, with the maps that say what each one waits for.
//! Memory only: a block reaches the tables only once stateless validation passed (§5.3 E3),
//! and a pending block is forgotten a few block intervals after it was first received (§4.5
//! step 8). So are the transactions that only pending blocks need (`held`): a restart forgets
//! the blocks, and with them every reason to keep those transactions.

use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::block::BlockHeader;
use crate::hash::{BlockHash, TxHash};
use crate::transaction::{Transaction, size_bytes};
use crate::tx_list_entry::TxListEntry;
use crate::units::{Height, PeerId};
use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::work::Work;

/// How a block reached the node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockOrigin {
    /// A `BlockAnnounce`: forwarded by the normal rules (design §2.5).
    Announce,
    /// A `Headers` reply during sync: not announced to peers, which already have it (§3.6).
    Sync,
}

/// A block waiting for its transactions or for its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingBlock {
    pub header: BlockHeader,
    /// The AuxPoW the block arrived with, checked on arrival.
    pub aux_pow: Box<AuxPow>,
    /// The block's transaction list, each hash with the public keys of the block's copy.
    pub tx_list: Vec<TxListEntry>,
    pub height: Height,
    /// Work of the chain ending at this block, from its ancestors' targets.
    pub total_work: Work,
    /// Transactions of which the node holds no verified copy signed by the keys `tx_list`
    /// names: a copy signed by other keys is no copy of the block's (design §4.4 step 3).
    pub missing: BTreeSet<TxHash>,
    /// Peers that announced it, first announcer first: the sources for its transactions.
    pub announcers: Vec<PeerId>,
    /// Seconds since the Unix epoch.
    pub first_received: u64,
    /// When the node last asked its announcers, of its own accord, for the transactions it
    /// lacks, in seconds since the Unix epoch: when it was first received, then each time the
    /// node asked again (design §4.5 step 5). A peer's later announcement does not move it.
    pub txs_asked_at: u64,
    pub origin: BlockOrigin,
}

/// The pending blocks and the `waiting_on_*` maps of design §5.2.
#[derive(Debug, Default)]
pub struct PendingBlocks {
    blocks: HashMap<BlockHash, PendingBlock>,
    /// The blocks that miss each copy: a block waits on the entry it lists for each
    /// transaction of its `missing` set.
    waiting_on_tx: HashMap<TxListEntry, BTreeSet<BlockHash>>,
    waiting_on_parent: HashMap<BlockHash, BTreeSet<BlockHash>>,
    /// Every transaction a pending block lists, missing or held, with the entry each of those
    /// blocks lists for it (design §5.2, `listed_by_pending`). Two blocks may list one hash with
    /// other keys.
    listed_by: HashMap<TxHash, BTreeMap<BlockHash, TxListEntry>>,
    /// Copies that a pending block lists and that the tables do not hold (design §5.2,
    /// `held_for_pending`), each verified, by the entry of its keys: a block needs the copy
    /// signed by the keys it lists. A key of `held` is always an entry of `listed_by`.
    held: HashMap<TxListEntry, Transaction>,
    /// The encoded sizes of the transactions in `held`, summed.
    held_bytes: usize,
    /// How many pending blocks each peer was the first to announce. A block's first announcer
    /// never changes: later ones are added after it.
    num_first_announced: HashMap<PeerId, usize>,
}

impl PendingBlocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn contains(&self, block_hash: BlockHash) -> bool {
        self.blocks.contains_key(&block_hash)
    }

    pub fn get(&self, block_hash: BlockHash) -> Option<&PendingBlock> {
        self.blocks.get(&block_hash)
    }

    pub fn get_mut(&mut self, block_hash: BlockHash) -> Option<&mut PendingBlock> {
        self.blocks.get_mut(&block_hash)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&BlockHash, &PendingBlock)> {
        self.blocks.iter()
    }

    /// Registers `block` and what it waits for; `parent_pending` says its parent is itself
    /// pending. A block already pending is left unchanged.
    pub fn insert(&mut self, block_hash: BlockHash, block: PendingBlock, parent_pending: bool) {
        if self.blocks.contains_key(&block_hash) {
            return;
        }
        if parent_pending {
            self.waiting_on_parent
                .entry(block.header.parent_hash)
                .or_default()
                .insert(block_hash);
        }
        for entry in &block.tx_list {
            if block.missing.contains(&entry.tx_hash) {
                self.waiting_on_tx
                    .entry(entry.clone())
                    .or_default()
                    .insert(block_hash);
            }
            self.listed_by
                .entry(entry.tx_hash)
                .or_default()
                .insert(block_hash, entry.clone());
        }
        if let Some(first_announcer) = block.announcers.first() {
            *self
                .num_first_announced
                .entry(*first_announcer)
                .or_default() += 1;
        }
        self.blocks.insert(block_hash, block);
    }

    /// Removes a block and discards signed copies no other pending block lists.
    pub fn remove(&mut self, block_hash: BlockHash) -> Option<PendingBlock> {
        let block = self.blocks.remove(&block_hash)?;
        Self::unregister(
            &mut self.waiting_on_parent,
            &block.header.parent_hash,
            block_hash,
        );
        for entry in &block.tx_list {
            Self::unregister(&mut self.waiting_on_tx, entry, block_hash);
            if let Some(listing) = self.listed_by.get_mut(&entry.tx_hash) {
                listing.remove(&block_hash);
                if listing.is_empty() {
                    self.listed_by.remove(&entry.tx_hash);
                }
            }
            if !self.lists_entry(entry) {
                self.unhold(entry);
            }
        }
        if let Some(first_announcer) = block.announcers.first()
            && let Some(num_blocks) = self.num_first_announced.get_mut(first_announcer)
        {
            *num_blocks -= 1;
            if *num_blocks == 0 {
                self.num_first_announced.remove(first_announcer);
            }
        }
        Some(block)
    }

    /// Whether a pending block lists `tx_hash`, with whatever keys, so that its data is held for
    /// validation whatever the pool decides (design §5.1).
    pub fn lists(&self, tx_hash: TxHash) -> bool {
        self.listed_by.contains_key(&tx_hash)
    }

    /// Whether a pending block lists `entry`: its transaction signed by its keys.
    pub fn lists_entry(&self, entry: &TxListEntry) -> bool {
        self.listed_by
            .get(&entry.tx_hash)
            .is_some_and(|listing| listing.values().any(|listed| listed == entry))
    }

    /// The pending blocks that list `entry`, in the order of their hashes.
    pub fn blocks_listing(&self, entry: &TxListEntry) -> Vec<BlockHash> {
        self.listed_by
            .get(&entry.tx_hash)
            .into_iter()
            .flatten()
            .filter(|(_, listed)| *listed == entry)
            .map(|(block_hash, _)| *block_hash)
            .collect()
    }

    /// Whether a pending block misses the copy of `entry`: it lists `entry`, and the node
    /// holds no copy signed by its keys.
    pub fn awaits(&self, entry: &TxListEntry) -> bool {
        self.waiting_on_tx.contains_key(entry)
    }

    /// Whether a pending block misses `tx_hash`, with whatever keys it lists.
    pub fn misses(&self, tx_hash: TxHash) -> bool {
        self.awaited_entry(tx_hash, &[]).is_some()
    }

    /// An entry of `tx_hash` that a pending block misses the copy of ([`Self::awaits`]), other
    /// than those in `declined`: the copy a request for the transaction names (design §4.5
    /// step 5). `None` when no pending block misses another. Of several, the one the lowest
    /// block hash lists.
    pub fn awaited_entry(&self, tx_hash: TxHash, declined: &[TxListEntry]) -> Option<TxListEntry> {
        self.listed_by
            .get(&tx_hash)?
            .values()
            .find(|entry| self.awaits(entry) && !declined.contains(entry))
            .cloned()
    }

    /// Holds a verified transaction for the pending blocks that list its entry (the keys of
    /// its signatures), until it enters the pool or a stored block ([`Self::unhold`]) or no
    /// pending block lists that entry any more ([`Self::remove`]). The caller holds only what
    /// the tables do not. Returns whether it is held after the call: `false` when no pending
    /// block lists its entry, as for a copy signed by other keys than a block lists.
    pub fn hold(
        &mut self,
        transaction: Transaction,
        chain_id: starknet_pq_ledger_core::ChainId,
    ) -> bool {
        let entry = TxListEntry::of_transaction(&transaction, chain_id);
        if !self.lists_entry(&entry) {
            return false;
        }
        if let Entry::Vacant(slot) = self.held.entry(entry) {
            self.held_bytes += size_bytes(&transaction);
            slot.insert(transaction);
        }
        true
    }

    /// Returns the signed copy the pending blocks held for `entry`.
    pub fn unhold(&mut self, entry: &TxListEntry) -> Option<Transaction> {
        let held = self.held.remove(entry)?;
        self.held_bytes -= size_bytes(&held);
        Some(held)
    }

    /// The copy of `entry` held for pending blocks alone, its signature verified.
    pub fn held_copy(&self, entry: &TxListEntry) -> Option<&Transaction> {
        self.held.get(entry)
    }

    /// The copies of `tx_hash` held for pending blocks alone, each verified, in the hash order of
    /// the blocks that list them; a copy two blocks list comes twice.
    pub fn held_copies(&self, tx_hash: TxHash) -> impl Iterator<Item = &Transaction> {
        self.listed_by
            .get(&tx_hash)
            .into_iter()
            .flat_map(BTreeMap::values)
            .filter_map(|entry| self.held.get(entry))
    }

    /// A copy of `tx_hash` held for pending blocks alone, whatever its keys: the first of
    /// [`Self::held_copies`].
    pub fn held(&self, tx_hash: TxHash) -> Option<&Transaction> {
        self.held_copies(tx_hash).next()
    }

    /// Whether pending blocks hold any signed copy of `tx_hash`.
    pub fn holds(&self, tx_hash: TxHash) -> bool {
        self.held(tx_hash).is_some()
    }

    /// The encoded sizes of the held transactions, summed, in bytes.
    pub const fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// Every pending block, in the order the held-bytes cap forgets them (design §4.5 step 8):
    /// deepest first, a block's depth being how many pending blocks lie between it and a stored
    /// block; among blocks as deep, first received earliest first; then the lowest hash. A block
    /// whose parent is stored (depth 0) validates as soon as its transactions arrive, so in a
    /// header sync the block it needs next stays; near the head, where every candidate's parent
    /// is stored, a block that has waited longest goes before a new one.
    pub fn forget_order(&self) -> Vec<BlockHash> {
        let mut depths: HashMap<BlockHash, usize> = HashMap::new();
        for block_hash in self.blocks.keys() {
            self.fill_depth(*block_hash, &mut depths);
        }
        let mut order: Vec<(Reverse<usize>, u64, BlockHash)> = self
            .blocks
            .iter()
            .map(|(block_hash, block)| {
                (
                    Reverse(depths[block_hash]),
                    block.first_received,
                    *block_hash,
                )
            })
            .collect();
        order.sort();
        order
            .into_iter()
            .map(|(_, _, block_hash)| block_hash)
            .collect()
    }

    /// Whether `block_hash` lists a held transaction, alone or with other pending blocks: held
    /// bytes it shares are released once every block listing them is forgotten. It reads the
    /// block's own list only, so asking it of every pending block costs what they list, not
    /// what their subtrees do.
    pub fn lists_held(&self, block_hash: BlockHash) -> bool {
        self.blocks.get(&block_hash).is_some_and(|block| {
            block
                .tx_list
                .iter()
                .any(|entry| self.held.contains_key(entry))
        })
    }

    /// Records in `depths` the depth of `block_hash` and of the pending blocks between it and
    /// one whose depth is known or whose parent is not pending, walking up once.
    fn fill_depth(&self, block_hash: BlockHash, depths: &mut HashMap<BlockHash, usize>) {
        let mut path = Vec::new();
        let mut current = block_hash;
        let known_depth = loop {
            if let Some(depth) = depths.get(&current) {
                break Some(*depth);
            }
            path.push(current);
            match self.blocks.get(&current) {
                Some(block) if self.blocks.contains_key(&block.header.parent_hash) => {
                    current = block.header.parent_hash;
                }
                _ => break None,
            }
        };
        let first_depth = known_depth.map_or(0, |known| known + 1);
        for (depth, hash) in (first_depth..).zip(path.into_iter().rev()) {
            depths.insert(hash, depth);
        }
    }

    /// Marks the copy of `entry` held: its transaction leaves the missing set of every block
    /// that lists `entry`, and of no block that lists it with other keys. Returns the blocks
    /// that now miss nothing, in hash order.
    pub fn tx_arrived(&mut self, entry: &TxListEntry) -> Vec<BlockHash> {
        let Some(waiting) = self.waiting_on_tx.remove(entry) else {
            return Vec::new();
        };
        let mut complete = Vec::new();
        for block_hash in waiting {
            if let Some(block) = self.blocks.get_mut(&block_hash) {
                block.missing.remove(&entry.tx_hash);
                if block.missing.is_empty() {
                    complete.push(block_hash);
                }
            }
        }
        complete
    }

    /// The pending blocks waiting for the copy of `entry`, in hash order.
    pub fn waiting_on_tx(&self, entry: &TxListEntry) -> Vec<BlockHash> {
        self.waiting_on_tx
            .get(entry)
            .map(|waiting| waiting.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Releases the children of `parent_hash` (it was stored or dropped), in hash order.
    pub fn take_children(&mut self, parent_hash: BlockHash) -> Vec<BlockHash> {
        self.waiting_on_parent
            .remove(&parent_hash)
            .map(|children| children.into_iter().collect())
            .unwrap_or_default()
    }

    /// `block_hash` and every pending block below it, parents before children.
    pub fn with_descendants(&self, block_hash: BlockHash) -> Vec<BlockHash> {
        let mut result = vec![block_hash];
        let mut index = 0;
        while index < result.len() {
            if let Some(children) = self.waiting_on_parent.get(&result[index]) {
                result.extend(children.iter().copied());
            }
            index += 1;
        }
        result
    }

    /// Blocks first received before `cutoff` (seconds since the Unix epoch), in hash order.
    pub fn received_before(&self, cutoff: u64) -> Vec<BlockHash> {
        let mut old: Vec<BlockHash> = self
            .blocks
            .iter()
            .filter(|(_, block)| block.first_received < cutoff)
            .map(|(block_hash, _)| *block_hash)
            .collect();
        old.sort();
        old
    }

    /// Pending blocks whose first announcer is `peer`. Kept as a count per peer: this is asked
    /// once for every header of a sync reply, and a walk over all pending blocks each time
    /// would grow with both.
    pub fn count_from(&self, peer: PeerId) -> usize {
        let num_blocks = self.num_first_announced.get(&peer).copied().unwrap_or(0);
        debug_assert_eq!(
            num_blocks,
            self.blocks
                .values()
                .filter(|block| block.announcers.first() == Some(&peer))
                .count(),
            "the count per peer follows every insert and remove"
        );
        num_blocks
    }

    fn unregister<K: Eq + std::hash::Hash>(
        map: &mut HashMap<K, BTreeSet<BlockHash>>,
        key: &K,
        block_hash: BlockHash,
    ) {
        if let Some(waiting) = map.get_mut(key) {
            waiting.remove(&block_hash);
            if waiting.is_empty() {
                map.remove(key);
            }
        }
    }
}

#[cfg(test)]
#[path = "pending_test.rs"]
mod pending_test;
