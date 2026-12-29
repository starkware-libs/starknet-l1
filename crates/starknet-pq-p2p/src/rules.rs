//! Difficulty and block subsidy.

use crate::block::BlockHeader;
use crate::config::GenesisParams;
use crate::hash::BlockHash;
use crate::storage::StoredHeader;
use starknet_pq_ledger_core::{Amount, Encode};
use starknet_pq_pow::compact_target::CompactTarget;

/// Tags of the constant subsidy and fixed difficulty rules in the genesis config (design §6.6).
const CONSTANT_SUBSIDY_TAG: u8 = 0;
const FIXED_TARGET_TAG: u8 = 0;

/// The consensus rules the peer protocol defers to.
pub trait ConsensusRules {
    /// Appends the launch subsidy rule followed by the launch difficulty rule to `out`
    /// in the canonical genesis encoding (design §6.6). Each rule starts with a one-byte
    /// tag. The subsidy and difficulty tags are numbered independently. Omit later upgrades.
    fn encode_genesis_rules(&self, out: &mut Vec<u8>);

    /// The target a child of `parent` must carry (the Work rule). `genesis` supplies the
    /// starting target and timestamp committed in the genesis header. For adjustments that
    /// look at several blocks, `ancestor` resolves the parent's ancestors. Returns `None` if
    /// `ancestor` lacks a header the rule needs to determine the target.
    fn next_target(
        &self,
        genesis: GenesisParams,
        parent: &StoredHeader,
        ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Option<CompactTarget>;

    /// The reward minted into the header's reward address when the block is applied, on top of
    /// the fees of its transactions (design §6.4).
    fn block_reward(&self, header: &BlockHeader) -> Amount;
}

/// Constant difficulty target and block subsidy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedTargetRules {
    /// The reward minted per block (design §6.4): constant.
    pub reward: Amount,
}

impl ConsensusRules for FixedTargetRules {
    fn encode_genesis_rules(&self, out: &mut Vec<u8>) {
        let Self { reward } = self;
        out.push(CONSTANT_SUBSIDY_TAG);
        reward.encode_to(out);
        out.push(FIXED_TARGET_TAG);
    }

    fn next_target(
        &self,
        genesis: GenesisParams,
        _parent: &StoredHeader,
        _ancestor: &dyn Fn(BlockHash) -> Option<StoredHeader>,
    ) -> Option<CompactTarget> {
        Some(genesis.difficulty_target)
    }

    fn block_reward(&self, _header: &BlockHeader) -> Amount {
        self.reward
    }
}

#[cfg(test)]
#[path = "rules_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "rules_test.rs"]
mod rules_test;
