//! The consensus rules of a development network: a fixed or adjusted target and a schedule of block rewards.

use starknet_pq_ledger_core::{Amount, Encode, encode_option_with};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::config::GenesisParams;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::issuance_schedule::IssuanceSchedule;
use starknet_pq_p2p::rules::ConsensusRules;
use starknet_pq_p2p::storage::StoredHeader;
use starknet_pq_pow::compact_target::CompactTarget;

use crate::difficulty_adjustment::DifficultyAdjustment;

/// Inverse square root issuance with 96 fractional bits (design §§6.4 and 6.6).
const INVERSE_SQUARE_ROOT_TAG: u8 = 1;

/// What the peer protocol defers to on a devnet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevnetRules {
    /// How the target follows the parent's timestamp. `None` keeps the genesis target.
    pub difficulty_adjustment: Option<DifficultyAdjustment>,
    /// The reward each block mints, by its height (design §6.4).
    pub issuance_schedule: IssuanceSchedule,
}

impl ConsensusRules for DevnetRules {
    fn encode_genesis_rules(&self, out: &mut Vec<u8>) {
        let Self {
            issuance_schedule,
            difficulty_adjustment,
        } = self;
        let IssuanceSchedule {
            total_rewards,
            decay_blocks,
        } = issuance_schedule;
        out.push(INVERSE_SQUARE_ROOT_TAG);
        total_rewards.encode_to(out);
        decay_blocks.get().encode_to(out);
        // The option tag distinguishes a fixed target from ASERT anchored at genesis.
        encode_option_with(difficulty_adjustment.as_ref(), out, |adjustment, out| {
            let DifficultyAdjustment {
                block_interval_secs,
                half_life_secs,
            } = adjustment;
            block_interval_secs.encode_to(out);
            half_life_secs.get().encode_to(out);
        });
    }

    fn next_target(
        &self,
        genesis: GenesisParams,
        parent: &StoredHeader,
        _ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Option<CompactTarget> {
        Some(match &self.difficulty_adjustment {
            Some(adjustment) => adjustment.next_target(genesis, &parent.header),
            None => genesis.difficulty_target,
        })
    }

    fn block_reward(&self, header: &BlockHeader) -> Amount {
        self.issuance_schedule.block_reward(header.height)
    }
}

#[cfg(test)]
#[path = "devnet_rules_test.rs"]
mod devnet_rules_test;
