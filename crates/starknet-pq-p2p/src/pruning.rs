//! The pruning pass: what a node deletes of the blocks past the cut-offs of its
//! [`Retention`], in bounded batches from a stored position.
//!
//! [`prune_plan`] reads the storage and returns the writes of one batch, which the node
//! writes on a tick (`node/depth_pruning.rs`). A batch may stop inside a block: the block's
//! list of transactions goes with the first piece, so the block reads as pruned from then on,
//! and the entries no batch got to are stored as the leftover, which the next batch starts
//! with.
//!
//! Undo records go once their block is past their cut-off. Transactions go once a proof covers
//! their block as well, and by whole ranges of the proven chain (design §8.4): the node derives a
//! range from the lists of all its blocks, so it keeps those of a range that a reorg could still
//! drop, and those of blocks no range covers yet. A block off the current chain goes with the
//! undo records of its height, whatever the bodies' cut-off: no chain the node still follows holds
//! it, and no proof ever covers it.
//!
//! A batch only deletes blocks of the current chain that are past a cut-off, which no reorg
//! reverts from then on (`ChainIndex::passes_follow_floor`), and blocks off it below the floor
//! of the undo records, which no reorg returns to for the same reason. So a plan stays right when
//! the head moves between the read and the write.
//! It does not when a block is stored in between that lists a transaction the plan deletes
//! the row of: the plan took the row for one no other stored block lists. The node plans and
//! writes within one event, so nothing comes between.

use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::duration_counts::DurationCounts;
use crate::hash::BlockHash;
use crate::retention::{BlocksKept, Retention};
use crate::storage::{PruneFloors, PruneLeftover, Storage, WriteOp};
use crate::tx_list_entry::TxListEntry;
use crate::units::Height;

/// The bound of a batch of a node that is given none, in transactions. A full batch holds the
/// node's loop for about 5 ms (measured on a virtual machine, on a database of 450 MiB). A batch a
/// tick is then 384 transactions a second, 1.9 times what a chain adds whose blocks hold up to
/// 4,096 transactions and come 20 seconds apart, about 205 a second.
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
    /// The rule is one for every retention: a node that keeps every body would keep up with
    /// less, and is held to the same bound. That refuses 0 on every chain.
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
    /// The writes of the batch, for storage to apply as one: their order carries no meaning.
    /// Empty when nothing may go.
    pub ops: Vec<WriteOp>,
    /// Blocks the batch starts to prune: of their undo record, or of their list of
    /// transactions.
    pub num_blocks: u64,
    /// Transactions whose body the batch deletes.
    pub num_txs: u64,
    /// Blocks that may go and that the batch leaves for the next, the one it stopped inside
    /// included. While there are more ranges of the proven chain to delete than the batch looked
    /// at, every block below the cut-off of the bodies counts as one that may go.
    pub lag_blocks: u64,
    /// How many of the side blocks the batch was given it was over, from the first on: those it
    /// starts to prune, and those pruned already.
    pub num_side_blocks: usize,
}

impl PrunePlan {
    /// Starts to prune the block `block_hash`: of its undo record if `prunes_undo`, and of its
    /// list if `listed` gives it, with as many of its transactions as `budget_left`, at least
    /// 1, allows. A block that gives none takes one of it. Returns the entries it left.
    fn prune_block<S: Storage>(
        &mut self,
        other_lists: &mut OtherLists<'_, S>,
        block_hash: BlockHash,
        prunes_undo: bool,
        listed: Option<Vec<TxListEntry>>,
        budget_left: &mut usize,
    ) -> Option<PruneLeftover> {
        // A count for the node's metrics: saturating.
        self.num_blocks = self.num_blocks.saturating_add(1);
        self.ops.push(WriteOp::PruneBlock {
            block_hash,
            undo: prunes_undo,
            list: listed.is_some(),
        });
        let listed = listed.unwrap_or_default();
        if listed.is_empty() {
            *budget_left -= 1;
            return None;
        }
        self.prune_txs(other_lists, block_hash, 0, listed, budget_left)
    }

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
        other_lists.pruned_blocks.insert(block_hash);
        let num_taken = listed.len().min(*budget_left);
        let left = listed.split_off(num_taken);
        if !listed.is_empty() {
            *budget_left -= num_taken;
            let mut entries = Vec::new();
            let mut bodies = Vec::new();
            for entry in &listed {
                // What another stored block lists stays: that block, on the current chain or
                // off it, still reads the rows. One that lists the transaction with the same keys
                // reads the entry; one that lists it with other keys, the body alone.
                match other_lists.listing(entry) {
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
/// floors and the leftover `storage` holds. `side_blocks` are the blocks off the current chain
/// that may still hold their list of transactions, the lowest first: once it is through with
/// the current chain, the batch goes over those below the undo records' floor. The batch takes at
/// most `max_txs` entries of the blocks' lists of transactions, a block that gives none counting
/// for one, so that a run of empty blocks, or of side blocks pruned already, is bounded too. It
/// may stop inside a block, whose other entries it stores as the leftover; the next batch starts
/// with them, whatever `retention` says by then, since that block's list is gone. With a
/// `max_txs` of 0 it plans nothing.
///
/// The block at `head_height` itself always stays, whatever `retention` keeps: a node reads
/// its head's list and undo record. So do the block at `first_undecided` and every block above
/// it, which the finality windows may still leave; `None` when there is no such block. The list
/// and the transactions of a block also stay until it is in a range of the proven chain of
/// which every block may go.
///
/// # Panics
///
/// If a height below the head has no block in `storage`'s current chain, or a block at or
/// above the bodies' floor has no list of transactions: both are written with the block.
pub fn prune_plan<S: Storage>(
    storage: &S,
    retention: &Retention,
    head_height: Height,
    first_undecided: Option<Height>,
    side_blocks: impl IntoIterator<Item = (Height, BlockHash)>,
    max_txs: usize,
) -> PrunePlan {
    let floors = storage.prune_floors();
    let leftover = storage.prune_leftover();
    // The highest a floor may go, whatever the retention.
    let max_end = first_undecided.map_or(head_height, |height| height.min(head_height));
    // The first height each kind keeps: never past that end, and a floor that is already
    // there, or past it after a reorg to a shorter chain, has nothing to do.
    let end_above = |kept: BlocksKept, floor: Height| {
        kept.first_kept(head_height)
            .map_or(floor, |first_kept| first_kept.min(max_end).max(floor))
    };
    let undo_end = end_above(retention.undo(), floors.undo);
    let bodies_cut_off = end_above(retention.bodies(), floors.bodies_end);

    let mut plan = PrunePlan::default();
    let mut budget_left = max_txs;
    let mut other_lists = OtherLists {
        storage,
        lists: HashMap::new(),
        pruned_blocks: HashSet::new(),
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
    let mut new_floors = floors;
    let mut next_range_end = end_of_next_range(storage, new_floors, bodies_cut_off);
    // A block that leaves entries took the last of the budget.
    while budget_left > 0 {
        let undo_height = (new_floors.undo < undo_end).then_some(new_floors.undo);
        let is_in_range = new_floors.bodies < new_floors.bodies_end;
        let bodies_height = (is_in_range || next_range_end.is_some()).then_some(new_floors.bodies);
        // The lower floor that has work: the two may be as far apart as the chain is long.
        let Some(height) = undo_height.into_iter().chain(bodies_height).min() else {
            break;
        };
        let prunes_undo = undo_height == Some(height);
        let prunes_bodies = bodies_height == Some(height);
        if prunes_bodies && !is_in_range {
            // At the first block of a range: only now is the node to go through it.
            new_floors.bodies_end =
                next_range_end.expect("bodies outside a range have work only when one follows");
            next_range_end = end_of_next_range(storage, new_floors, bodies_cut_off);
        }
        let block_hash = storage
            .main_chain_at(height)
            .expect("a height below the head has a block of the current chain");
        let listed = prunes_bodies.then(|| {
            storage
                .block_txs(block_hash)
                .expect("a block of the current chain at or above the bodies' floor has its list")
        });
        new_leftover = plan.prune_block(
            &mut other_lists,
            block_hash,
            prunes_undo,
            listed,
            &mut budget_left,
        );
        if prunes_undo {
            new_floors.undo = height.plus(1);
        }
        if prunes_bodies {
            new_floors.bodies = height.plus(1);
        }
    }
    if new_floors != floors {
        plan.ops
            .push(WriteOp::SetPruneFloors { floors: new_floors });
    }
    // A batch with budget left here is through with the undo records: their floor is at its end.
    // One without takes no side block, and counts in its lag those the next batches get to.
    let mut side_blocks = side_blocks
        .into_iter()
        .take_while(|(height, _)| *height < undo_end);
    while budget_left > 0
        && let Some((_, block_hash)) = side_blocks.next()
    {
        plan.num_side_blocks += 1;
        // A side block without its list lost it to an earlier batch.
        let Some(listed) = storage.block_txs(block_hash) else {
            budget_left -= 1;
            continue;
        };
        new_leftover = plan.prune_block(
            &mut other_lists,
            block_hash,
            false,
            Some(listed),
            &mut budget_left,
        );
    }
    // A metric: the heights either kind is still to go over, a height of both counted once,
    // the side blocks left, and the block the batch stopped inside.
    let bodies_lag_end = if next_range_end.is_some() {
        bodies_cut_off
    } else {
        new_floors.bodies_end
    };
    let undo_left = undo_end - new_floors.undo;
    let bodies_left = bodies_lag_end - new_floors.bodies;
    let both_left = undo_end.min(bodies_lag_end) - new_floors.undo.max(new_floors.bodies);
    plan.lag_blocks = undo_left
        .saturating_add(bodies_left)
        .saturating_sub(both_left)
        .saturating_add(u64::try_from(side_blocks.count()).unwrap_or(u64::MAX))
        .saturating_add(u64::from(new_leftover.is_some()));
    if start_of(&new_leftover) != leftover_start {
        plan.ops.push(WriteOp::SetPruneLeftover {
            leftover: new_leftover,
        });
    }
    plan
}

/// The [`PruneFloors::bodies_end`] of the range of the proven chain that follows the one of
/// `floors`, if every block of it is below `cut_off`.
fn end_of_next_range<S: Storage>(
    storage: &S,
    floors: PruneFloors,
    cut_off: Height,
) -> Option<Height> {
    if floors.bodies_end >= cut_off {
        return None;
    }
    let range_start = storage
        .main_chain_at(floors.last_of_pruned_ranges())
        .expect("a height below the head has a block of the current chain");
    let range = storage.proven_range(range_start)?;
    // A row that does not go forward is not a chain of ranges.
    (floors.bodies_end..cut_off)
        .contains(&range.last_height)
        .then(|| range.last_height.plus(1))
}

/// How the stored blocks other than those a batch prunes list a transaction of one of them.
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
    /// The blocks this batch takes transactions of. It starts on a block only when it is
    /// through with the one before, so for the next they list nothing any more, though
    /// `storage` still says they do.
    pruned_blocks: HashSet<BlockHash>,
}

impl<S: Storage> OtherLists<'_, S> {
    /// How the stored blocks but those the batch prunes, the one it is at included, list the
    /// transaction of `entry`.
    ///
    /// # Panics
    ///
    /// If one of them has no list of transactions, or none at the position the index names.
    /// Only the pass deletes a list, and it keeps index entries past the list only for the
    /// leftover, which each batch starts with.
    fn listing(&mut self, entry: &TxListEntry) -> Listing {
        let mut listing = Listing::None;
        for (other_hash, position) in self.storage.blocks_including(entry.tx_hash) {
            if self.pruned_blocks.contains(&other_hash) {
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
            num_side_blocks: _,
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
