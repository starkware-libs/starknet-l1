//! Pruning by depth: what the node deletes of the blocks behind its head, as its retention
//! says (`NodeConfig::retention`).

use crate::node::Node;
use crate::pruning::prune_plan;
use crate::rules::ConsensusRules;
use crate::storage::Storage;

impl<S: Storage, R: ConsensusRules> Node<S, R> {
    /// On a tick: one batch of the pruning pass, of at most `NodeConfig::prune_batch_txs`
    /// transactions, in a write of its own. The bound holds whatever there is to delete, a
    /// full block or the backlog of a node that starts to prune a long chain, so a tick never
    /// holds the node's loop for more than one batch.
    ///
    /// A node whose retention deletes nothing by depth does not run the pass: what an
    /// earlier run with another retention left of a block stays until the node prunes again.
    pub(super) fn prune_by_depth_tick(&mut self) {
        if !self.config.retention.prunes_by_depth() {
            return;
        }
        let plan = prune_plan(
            &self.storage,
            &self.config.retention,
            self.chain.head().height,
            self.config.prune_batch_txs.get(),
        );
        self.metrics.prune.record(&plan);
        if !plan.ops.is_empty() {
            self.storage.write(plan.ops);
        }
    }
}

#[cfg(test)]
#[path = "depth_pruning_test.rs"]
mod depth_pruning_test;
