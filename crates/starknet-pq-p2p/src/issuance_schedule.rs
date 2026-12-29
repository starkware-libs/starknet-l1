//! The schedule of block rewards: a fixed total, minted more and more slowly and never exceeded.

use core::num::NonZeroU64;

use ruint::aliases::U256;
use starknet_pq_ledger_core::Amount;

use crate::units::Height;

/// The fraction bits of the square root [`IssuanceSchedule::minted_by`] takes. With them a
/// `u64` decay period shifted by twice as many still fits 256 bits, and so does a `u128`
/// total times the root.
const ROOT_FRACTION_BITS: usize = 96;

/// How much the blocks of a chain mint, by height. The rewards of the blocks 1 to `height`
/// add up to
///
/// ```text
/// total_rewards × (1 − √(decay_blocks / (decay_blocks + height)))
/// ```
///
/// computed in integers with a square root of 96 fraction bits: the sum computed is at or
/// above that value, by less than `total_rewards / 2^96 + 1` base units, which is under two
/// base units for a total below 2^96. The sum grows towards `total_rewards` more and more
/// slowly, and half the total is minted by height `3 × decay_blocks`.
///
/// A block's reward is the difference of the computed sum at its height and at its parent's,
/// so every node computes the same reward. What holds exactly, whatever the parameters: the
/// sum never decreases with the height, it is at most `total_rewards`, and the rewards of a
/// chain add up to the sum at its head. A reward takes the rounding of two sums, so a block
/// can be above the one before it, by less than twice that margin, or have no reward between
/// two that have one, and a small total is minted in full at a finite height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IssuanceSchedule {
    /// What all blocks together mint at most, in base units.
    pub total_rewards: Amount,
    /// How slowly the rewards shrink, in blocks: the first block mints about
    /// `total_rewards / (2 × decay_blocks)`.
    pub decay_blocks: NonZeroU64,
}

impl IssuanceSchedule {
    /// The reward the block at `height` mints. Genesis mints none (design §6.6).
    pub fn block_reward(&self, height: Height) -> Amount {
        let Some(parent_height) = height.minus(1) else {
            return Amount(0);
        };
        self.minted_by(height)
            .checked_sub(self.minted_by(parent_height))
            .expect("the sum of the rewards does not decrease with the height")
    }

    /// The rewards of the blocks 1 to `height` together: at most `total_rewards`.
    ///
    /// Rounds in favor of the cap: the part of the total not minted yet,
    /// `total_rewards × root / 2^96`, is rounded down after the root is, where `root` is
    /// `√(decay_blocks × 2^192 / (decay_blocks + height))` in whole numbers.
    pub fn minted_by(&self, height: Height) -> Amount {
        let decay_blocks = U256::from(self.decay_blocks.get());
        let scaled_decay_blocks = decay_blocks
            .checked_shl(2 * ROOT_FRACTION_BITS)
            .expect("a `u64` shifted by 192 bits fits 256");
        let decay_blocks_plus_height = decay_blocks
            .checked_add(U256::from(height.0))
            .expect("the sum of two `u64` values fits 256 bits");
        // The divisor is not zero, since the decay period is not.
        let ratio = scaled_decay_blocks / decay_blocks_plus_height;
        // At most 2^96, at genesis.
        let root = integer_sqrt(ratio);
        let not_minted = U256::from(self.total_rewards.0)
            .checked_mul(root)
            .expect("a `u128` times a root of at most 2^96 is below 2^224")
            >> ROOT_FRACTION_BITS;
        let not_minted = u128::try_from(not_minted)
            .expect("the total times a root of at most one is at most the total");
        self.total_rewards
            .checked_sub(Amount(not_minted))
            .expect("the part not minted is at most the total")
    }
}

/// The largest whole number whose square is at most `square`, by Newton's method from above.
fn integer_sqrt(square: U256) -> U256 {
    if square.is_zero() {
        return U256::ZERO;
    }
    // A power of two that is at least the root: the steps then only descend to it.
    let mut root = U256::ONE
        .checked_shl(square.bit_len().div_ceil(2))
        .expect("half the bits of a 256-bit number are at most 128");
    loop {
        // The estimate is at least the root and at most 2^128, so the quotient, which is
        // below the root plus three, is at most 2^128 plus two.
        let next = root
            .checked_add(square / root)
            .expect("an estimate and a quotient of at most 2^128 plus two add up below 2^256")
            >> 1;
        if next >= root {
            return root;
        }
        root = next;
    }
}

#[cfg(test)]
#[path = "issuance_schedule_test.rs"]
mod issuance_schedule_test;
