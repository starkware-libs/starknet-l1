//! Pruning by depth: what the node deletes of the blocks behind its head, as its retention
//! says (`NodeConfig::retention`).

use std::time::Instant;

use crate::node::Node;
use crate::pruning::prune_plan;
use crate::rules::ConsensusRules;
use crate::storage::{Storage, WriteOp};
use crate::tx_list_entry::TxListEntry;
use crate::units::Height;

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// On a tick: one batch of the pruning pass, of at most `NodeConfig::prune_batch_txs`
    /// transactions, in a write of its own. The bound holds whatever there is to delete, a
    /// full block or the backlog of a node that starts to prune a long chain, so a tick never
    /// holds the node's loop for more than one batch.
    ///
    /// A node whose retention deletes nothing by depth does not run the pass: what an
    /// earlier run with another retention left of a block stays until the node prunes again.
    ///
    /// The first block the finality windows have not decided ([`Self::first_undecided`]) and
    /// every block above it stay whatever their number. A chain the node could still
    /// follow and that leaves a block it just pruned is no longer fetched.
    pub(super) fn prune_by_depth_tick(&mut self, now: u64) {
        if !self.config.retention.prunes_by_depth() {
            return;
        }
        // A metric (`duration_counts.rs`): no decision reads it.
        let started = Instant::now();
        let first_undecided = self.first_undecided();
        let plan = prune_plan(
            &self.storage,
            &self.config.retention,
            self.chain.head().height,
            first_undecided,
            self.chain.unpruned_side_blocks(),
            self.config.prune_batch_txs.get(),
        );
        self.metrics.prune.record(&plan);
        self.chain.side_blocks_pruned(plan.num_side_blocks);
        if !plan.ops.is_empty() {
            let unsigned_entries = self.hold_pruned_copies_for_pending(&plan.ops);
            self.storage.write(plan.ops);
            for entry in unsigned_entries {
                for block_hash in self.pending.blocks_listing(&entry) {
                    self.drop_pending_subtree(block_hash, false, now);
                }
            }
            self.metrics
                .prune
                .batch_durations
                .observe(started.elapsed());
            if self.chain.set_prune_floors(self.storage.prune_floors()) {
                self.drop_fetches_off_the_floor(now);
            }
        }
    }

    /// The lowest live block of the current chain above the last decided one, which the
    /// finality windows may still leave; `None` when there is none.
    pub(crate) fn first_undecided(&mut self) -> Option<Height> {
        self.finality
            .as_mut()
            .and_then(|finality| finality.first_live_block_above_decided(&self.chain))
            .and_then(|block_hash| self.chain.main_chain_height(block_hash))
    }

    /// Holds in memory the copies that `ops` deletes and a pending block lists: the block does
    /// not miss them, since they were stored, and nothing would ask for them again. They count
    /// toward the cap of the held copies as any (design §4.5 step 8).
    ///
    /// Returns the entries it could not hold: stored with a proven mark and no signature
    /// (design §8.7). Once `ops` are written, the blocks that list them are to be forgotten,
    /// since they count the entries as held; fetched again, they ask for a signed copy.
    fn hold_pruned_copies_for_pending(&mut self, ops: &[WriteOp]) -> Vec<TxListEntry> {
        let mut unsigned_entries = Vec::new();
        for op in ops {
            let WriteOp::PruneTxs { entries, .. } = op else {
                continue;
            };
            for entry in entries {
                if !self.pending.lists_entry(entry) || self.in_memory_copy(entry).is_some() {
                    continue;
                }
                if let Some(transaction) = self.storage.listed_tx(entry) {
                    self.pending.hold(transaction, self.config.chain_id);
                } else if self.storage.has_entry(entry) {
                    unsigned_entries.push(entry.clone());
                }
            }
        }
        unsigned_entries
    }
}

#[cfg(test)]
#[path = "depth_pruning_test.rs"]
pub(super) mod depth_pruning_test;
