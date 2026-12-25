//! The pruning pass: what a node deletes of the blocks past the cut-offs of its
//! [`Retention`], in bounded batches from a stored position.
//!
//! [`prune_plan`] reads the storage and returns the writes of one batch, which the node
//! writes on a tick (`node/depth_pruning.rs`). A batch may stop inside a block: the block's
//! list of transactions goes with the first piece, so the block reads as pruned from then on,
//! and the entries no batch got to are stored as the leftover, which the next batch starts
//! with.
//!
//! A batch only deletes blocks of the current chain that are past a cut-off, which a reorg
//! never reaches, so a plan stays right when the head moves between the read and the write.
//! It does not when a block is stored in between that lists a transaction the plan deletes
//! the row of: the plan took the row for one no other stored block lists. The node plans and
//! writes within one event, so nothing comes between.

use std::collections::HashMap;
use std::fmt;

use crate::duration_counts::DurationCounts;
use crate::hash::BlockHash;
use crate::retention::{BlocksKept, Retention};
use crate::storage::{PruneFloors, PruneLeftover, Storage, WriteOp};
use crate::tx_list_entry::TxListEntry;
use crate::units::Height;

/// The bound of a batch of a node that is given none, in transactions. A node on redb deletes a
/// transaction in about 0.27 ms (measured on a development network), so a full batch holds
/// its loop for about a tenth of a second. A batch a tick is then 384 transactions a second,
/// 1.9 times what a chain adds whose blocks hold up to 4,096 transactions and come 20 seconds
/// apart, about 205 a second.
pub const PRUNE_TXS_PER_BATCH: usize = 384;

/// The bound of a batch of the pruning pass (`max_txs` of [`prune_plan`]). The node prunes
/// one batch a tick, so it is both the most transactions one batch holds the node's loop for
/// and the most the node deletes a second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneBatchTxs(usize);

impl PruneBatchTxs {
    /// The bound of a node that is given none ([`PRUNE_TXS_PER_BATCH`]). It is not checked
    /// against a chain: a node checks it against its own when it prunes
    /// (`NodeConfig::validate`).
    pub const DEFAULT: Self = Self(PRUNE_TXS_PER_BATCH);

    /// A bound of `num_txs` transactions on a chain whose blocks hold up to
    /// `max_txs_per_block` transactions and come `block_interval_secs` apart.
    ///
    /// # Errors
    ///
    /// [`PruneBatchError`] when `num_txs` is below [`min_prune_batch_txs`] of that chain: a
    /// node that deletes bodies with such a bound would fall behind full blocks without end.
    /// The rule is one for every retention: a node that deletes undo records alone would keep
    /// up with less, and is held to the same bound. That refuses 0 on every chain.
    ///
    /// # Panics
    ///
    /// If `block_interval_secs` is 0.
    pub fn new(
        num_txs: usize,
        max_txs_per_block: usize,
        block_interval_secs: u64,
    ) -> Result<Self, PruneBatchError> {
        let min = min_prune_batch_txs(max_txs_per_block, block_interval_secs);
        if num_txs < min {
            return Err(PruneBatchError { num_txs, min });
        }
        Ok(Self(num_txs))
    }

    /// The bound of a node that is given none on a chain whose blocks hold up to
    /// `max_txs_per_block` transactions and come `block_interval_secs` apart:
    /// [`PRUNE_TXS_PER_BATCH`], or [`min_prune_batch_txs`] of that chain where that is more,
    /// as on a development network of short block intervals.
    ///
    /// # Panics
    ///
    /// If `block_interval_secs` is 0.
    pub fn default_for(max_txs_per_block: usize, block_interval_secs: u64) -> Self {
        Self(PRUNE_TXS_PER_BATCH.max(min_prune_batch_txs(max_txs_per_block, block_interval_secs)))
    }

    /// The bound, in transactions.
    pub const fn get(self) -> usize {
        self.0
    }
}

/// The fewest transactions a batch a second must take to keep up with a chain whose blocks
/// hold up to `max_txs_per_block` transactions and come `block_interval_secs` apart: what full
/// blocks add each second, rounded up, and at least 1.
///
/// # Panics
///
/// If `block_interval_secs` is 0.
pub fn min_prune_batch_txs(max_txs_per_block: usize, block_interval_secs: u64) -> usize {
    let txs_per_sec = u64::try_from(max_txs_per_block)
        .expect("a usize fits a u64")
        .div_ceil(block_interval_secs);
    // At least 1 is the rule: a batch of none would never end.
    usize::try_from(txs_per_sec)
        .expect("no more than `max_txs_per_block`, a usize")
        .max(1)
}

/// A bound of a pruning batch below what the chain's full blocks add each second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneBatchError {
    /// The bound asked for, in transactions.
    pub num_txs: usize,
    /// The fewest the chain allows ([`min_prune_batch_txs`]).
    pub min: usize,
}

impl fmt::Display for PruneBatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { num_txs, min } = self;
        write!(
            formatter,
            "a pruning batch of {num_txs} transactions is below the {min} that this chain's \
             full blocks add each second"
        )
    }
}

impl std::error::Error for PruneBatchError {}

/// One batch of pruning.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrunePlan {
    /// The writes of the batch, the new floors and the new leftover last; empty when nothing
    /// may go.
    pub ops: Vec<WriteOp>,
    /// Blocks the batch starts to prune: of their undo record, or of their list of
    /// transactions.
    pub num_blocks: u64,
    /// Transactions whose body the batch deletes.
    pub num_txs: u64,
    /// Blocks past a cut-off that the batch leaves for the next, the one it stopped inside
    /// included.
    pub lag_blocks: u64,
}

impl PrunePlan {
    /// Adds the write that deletes the first entries of `listed`, which are the entries of
    /// the list of the block `block_hash` from `first_position` on: as many as `budget_left`
    /// allows, which it takes them from. Returns the entries it left.
    fn prune_txs<S: Storage>(
        &mut self,
        other_lists: &mut OtherLists<'_, S>,
        block_hash: BlockHash,
        first_position: u32,
        mut listed: Vec<TxListEntry>,
        budget_left: &mut usize,
    ) -> Option<PruneLeftover> {
        let num_taken = listed.len().min(*budget_left);
        let left = listed.split_off(num_taken);
        if !listed.is_empty() {
            *budget_left -= num_taken;
            let mut entries = Vec::new();
            let mut bodies = Vec::new();
            for entry in &listed {
                // What another stored block lists stays: that block is a side block, and
                // still reads the rows. One that lists the transaction with the same keys
                // reads the entry; one that lists it with other keys, the body alone.
                match other_lists.listing(block_hash, entry) {
                    Listing::None => {
                        entries.push(entry.clone());
                        bodies.push(entry.tx_hash);
                    }
                    Listing::OtherKeys => entries.push(entry.clone()),
                    Listing::SameKeys => {}
                }
            }
            // A count for the node's metrics: saturating.
            self.num_txs = self
                .num_txs
                .saturating_add(u64::try_from(bodies.len()).unwrap_or(u64::MAX));
            self.ops.push(WriteOp::PruneTxs {
                block_hash,
                first_position,
                listed: listed.iter().map(|entry| entry.tx_hash).collect(),
                entries,
                bodies,
            });
        }
        if left.is_empty() {
            return None;
        }
        let num_taken =
            u32::try_from(num_taken).expect("a block's list has fewer than 2^32 entries");
        Some(PruneLeftover {
            block_hash,
            first_position: first_position
                .checked_add(num_taken)
                .expect("a block's list has fewer than 2^32 entries"),
            listed: left,
        })
    }
}

/// One batch of what `retention` lets a node delete under a head at `head_height`, from the
/// floors and the leftover `storage` holds. The batch takes at most `max_txs` entries of the
/// blocks' lists of transactions, a block that gives none counting for one, so that a run of
/// empty blocks is bounded too. It may stop inside a block, whose other entries it stores as
/// the leftover; the next batch starts with them, whatever `retention` says by then, since
/// that block's list is gone. With a `max_txs` of 0 it plans nothing.
///
/// The block at `head_height` itself always stays, whatever `retention` keeps: a node reads
/// its head's list and undo record.
///
/// # Panics
///
/// If a height below the head has no block in `storage`'s current chain, or a block at or
/// above the bodies' floor has no list of transactions: both are written with the block.
pub fn prune_plan<S: Storage>(
    storage: &S,
    retention: &Retention,
    head_height: Height,
    max_txs: usize,
) -> PrunePlan {
    let floors = storage.prune_floors();
    let leftover = storage.prune_leftover();
    // The first height each kind keeps: never past the head, and a floor that is already
    // there, or past it after a reorg to a shorter chain, has nothing to do.
    let end_above = |kept: BlocksKept, floor: Height| {
        kept.first_kept(head_height)
            .map_or(floor, |first_kept| first_kept.min(head_height).max(floor))
    };
    let undo_end = end_above(retention.undo(), floors.undo);
    let bodies_end = end_above(retention.bodies(), floors.bodies);
    let end = undo_end.max(bodies_end);

    let mut plan = PrunePlan::default();
    let mut budget_left = max_txs;
    let mut other_lists = OtherLists {
        storage,
        lists: HashMap::new(),
    };
    // Where a leftover starts tells one from another: a batch that takes any of it moves that.
    let start_of = |leftover: &Option<PruneLeftover>| {
        leftover
            .as_ref()
            .map(|leftover| (leftover.block_hash, leftover.first_position))
    };
    let leftover_start = start_of(&leftover);
    let mut new_leftover = leftover.and_then(|leftover| {
        let PruneLeftover {
            block_hash,
            first_position,
            listed,
        } = leftover;
        plan.prune_txs(
            &mut other_lists,
            block_hash,
            first_position,
            listed,
            &mut budget_left,
        )
    });
    // The lowest height with something to prune: a floor that is at its end has no work, and
    // may be far below the other.
    let undo_start = if floors.undo < undo_end {
        floors.undo
    } else {
        end
    };
    let bodies_start = if floors.bodies < bodies_end {
        floors.bodies
    } else {
        end
    };
    let mut height = undo_start.min(bodies_start);
    // A block that leaves entries took the last of the budget.
    while height < end && budget_left > 0 {
        let prunes_undo = floors.undo <= height && height < undo_end;
        let prunes_bodies = floors.bodies <= height && height < bodies_end;
        if !prunes_undo && !prunes_bodies {
            // Past one kind's stretch and below the other's: no height between them has work,
            // and they may be as far apart as the chain is long.
            height = undo_start.max(bodies_start);
            continue;
        }
        let block_hash = storage
            .main_chain_at(height)
            .expect("a height below the head has a block of the current chain");
        // A count for the node's metrics: saturating.
        plan.num_blocks = plan.num_blocks.saturating_add(1);
        plan.ops.push(WriteOp::PruneBlock {
            block_hash,
            undo: prunes_undo,
            list: prunes_bodies,
        });
        let listed = if prunes_bodies {
            storage
                .block_txs(block_hash)
                .expect("a block of the current chain at or above the bodies' floor has its list")
        } else {
            Vec::new()
        };
        if listed.is_empty() {
            budget_left -= 1;
        } else {
            new_leftover =
                plan.prune_txs(&mut other_lists, block_hash, 0, listed, &mut budget_left);
        }
        height = height.plus(1);
    }

    let new_floors = PruneFloors {
        undo: height.min(undo_end).max(floors.undo),
        bodies: height.min(bodies_end).max(floors.bodies),
    };
    if new_floors != floors {
        plan.ops
            .push(WriteOp::SetPruneFloors { floors: new_floors });
    }
    // A metric: the heights either kind is still to go over, a height of both counted once,
    // and the block the batch stopped inside. The two stretches can lie apart, so the
    // distance from `height` to `end` is not it.
    let undo_left = undo_end - new_floors.undo;
    let bodies_left = bodies_end - new_floors.bodies;
    let both_left = undo_end.min(bodies_end) - new_floors.undo.max(new_floors.bodies);
    plan.lag_blocks = undo_left
        .saturating_add(bodies_left)
        .saturating_sub(both_left)
        .saturating_add(u64::from(new_leftover.is_some()));
    if start_of(&new_leftover) != leftover_start {
        plan.ops.push(WriteOp::SetPruneLeftover {
            leftover: new_leftover,
        });
    }
    plan
}

/// How the stored blocks other than the one a batch prunes list a transaction of it.
enum Listing {
    /// No other block lists it.
    None,
    /// Other blocks list it, each with other keys than the pruned block's entry.
    OtherKeys,
    /// Another block lists it with the keys of the pruned block's entry.
    SameKeys,
}

/// The lists of transactions of the stored blocks that list a transaction a batch prunes,
/// each read once in the batch: a block that lost a fork lists most of what the block that
/// won at its height does.
struct OtherLists<'a, S> {
    storage: &'a S,
    lists: HashMap<BlockHash, Vec<TxListEntry>>,
}

impl<S: Storage> OtherLists<'_, S> {
    /// How the stored blocks but `block_hash` list the transaction of `entry`.
    ///
    /// # Panics
    ///
    /// If one of them has no list of transactions, or none at the position the index names.
    /// Only blocks of the current chain below the bodies' floor lose their list. One of them
    /// keeps index entries past its list only while its last transactions are the leftover,
    /// and no other block of the chain lists those: a transaction is in one block of a chain.
    fn listing(&mut self, block_hash: BlockHash, entry: &TxListEntry) -> Listing {
        let mut listing = Listing::None;
        for (other_hash, position) in self.storage.blocks_including(entry.tx_hash) {
            if other_hash == block_hash {
                continue;
            }
            let list = self.lists.entry(other_hash).or_insert_with(|| {
                self.storage
                    .block_txs(other_hash)
                    .expect("another stored block that lists a pruned transaction has its list")
            });
            let position = usize::try_from(position).expect("a position fits a usize");
            let other_entry = list
                .get(position)
                .expect("an index entry names a position of its block's list");
            if other_entry == entry {
                return Listing::SameKeys;
            }
            listing = Listing::OtherKeys;
        }
        listing
    }
}

/// Counts of the pruning a node did, for metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneMetrics {
    /// Batches that deleted something.
    pub num_batches: u64,
    /// Blocks the batches started to prune.
    pub num_blocks: u64,
    /// Transactions whose body the batches deleted.
    pub num_txs: u64,
    /// Blocks past a cut-off left after the last batch, the one it stopped inside included:
    /// a level, not a count.
    pub lag_blocks: u64,
    /// How long each batch that deleted something took, its reads and its write.
    pub batch_durations: DurationCounts,
}

impl PruneMetrics {
    /// Counts the batch `plan`.
    pub(crate) fn record(&mut self, plan: &PrunePlan) {
        let PrunePlan {
            ops,
            num_blocks,
            num_txs,
            lag_blocks,
        } = plan;
        self.lag_blocks = *lag_blocks;
        if ops.is_empty() {
            return;
        }
        // Metrics: saturating.
        self.num_batches = self.num_batches.saturating_add(1);
        self.num_blocks = self.num_blocks.saturating_add(*num_blocks);
        self.num_txs = self.num_txs.saturating_add(*num_txs);
    }
}

#[cfg(test)]
#[path = "pruning_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "pruning_test.rs"]
mod pruning_test;
