//! The devnet's difficulty adjustment: ASERT anchored at the genesis block. Every block's target
//! is set by how far its parent's timestamp is from the schedule of one block per interval since
//! genesis. At the hash rate its starting difficulty was made for, the chain returns to that
//! schedule. After a lasting change of the hash rate it returns to the interval, and stays a
//! constant distance from the schedule: a half-life for each factor of 2.
//!
//! It reads the parent's timestamp alone, which a producer sets within the timestamp rules
//! (P2P design §6.3). A false one leaves nothing behind: once a block is stamped with the right
//! time, the next target is what it would have been without it.

use std::num::NonZeroU64;

use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::config::GenesisParams;
use starknet_pq_pow::compact_target::{CompactTarget, FullTarget};

/// The rule that sets the target of every block of a chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DifficultyAdjustment {
    /// The block interval the adjustment holds, in seconds, from 1 to
    /// [`MAX_BLOCK_INTERVAL_SECS`](crate::chain_params::MAX_BLOCK_INTERVAL_SECS).
    pub block_interval_secs: u64,
    /// A chain this many seconds behind its schedule has half its starting difficulty, and one
    /// this many ahead has twice it.
    pub half_life_secs: NonZeroU64,
}

impl DifficultyAdjustment {
    /// The target a child of `parent` must carry, starting at the timestamp and target of
    /// `genesis`. With `start_target` the genesis target, this is
    /// `start_target * 2^((parent timestamp - genesis timestamp - parent height * interval) / half-life)`,
    /// computed in integers ([`FullTarget::mul_power_of_two`]) and rounded down to the compact
    /// form, toward harder. A target past the easiest or the hardest a header may hold is that
    /// limit. The child of the genesis block has the target `start_target`.
    pub fn next_target(&self, genesis: GenesisParams, parent: &BlockHeader) -> CompactTarget {
        let GenesisParams {
            timestamp,
            difficulty_target,
        } = genesis;
        let scheduled_secs = i128::from(parent.height.0)
            .checked_mul(i128::from(self.block_interval_secs))
            .expect("a height below 2^64 times an interval of at most a day");
        let secs_behind_schedule = i128::from(parent.timestamp)
            .checked_sub(i128::from(timestamp))
            .and_then(|secs_since_genesis| secs_since_genesis.checked_sub(scheduled_secs))
            .expect("two times below 2^64 and a product below 2^81");
        difficulty_target
            .full()
            .mul_power_of_two(secs_behind_schedule, self.half_life_secs)
            // The rule itself: a target past a limit is the limit. One that does not fit 256
            // bits is past the easiest.
            .map_or(FullTarget::EASIEST, |target| {
                target.clamp(FullTarget::HARDEST, FullTarget::EASIEST)
            })
            .to_compact_rounded_down()
            .expect("a target between the hardest and the easiest has a compact form")
    }
}

#[cfg(test)]
#[path = "difficulty_adjustment_test.rs"]
mod difficulty_adjustment_test;
