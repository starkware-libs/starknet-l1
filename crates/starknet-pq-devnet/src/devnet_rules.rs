//! The consensus rules of a development network: a fixed or adjusted target and a schedule of block rewards.

use starknet_pq_ledger_core::Amount;
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::issuance_schedule::IssuanceSchedule;
use starknet_pq_p2p::rules::ConsensusRules;
use starknet_pq_p2p::storage::StoredHeader;
use starknet_pq_pow::compact_target::CompactTarget;

use crate::difficulty_adjustment::DifficultyAdjustment;

/// What the peer protocol defers to on a devnet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevnetRules {
    /// The genesis block's target.
    pub start_target: CompactTarget,
    /// How the target follows the parent's timestamp; `None` keeps every block at `start_target`.
    pub difficulty_adjustment: Option<DifficultyAdjustment>,
    /// The reward each block mints, by its height (design §6.4).
    pub issuance_schedule: IssuanceSchedule,
}

impl ConsensusRules for DevnetRules {
    fn next_target(
        &self,
        parent: &StoredHeader,
        _ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Option<CompactTarget> {
        Some(match &self.difficulty_adjustment {
            Some(adjustment) => adjustment.next_target(self.start_target, &parent.header),
            None => self.start_target,
        })
    }

    fn block_reward(&self, header: &BlockHeader) -> Amount {
        self.issuance_schedule.block_reward(header.height)
    }
}

#[cfg(test)]
#[path = "devnet_rules_test.rs"]
mod devnet_rules_test;
