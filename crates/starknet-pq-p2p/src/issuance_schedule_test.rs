use proptest::prelude::*;

use super::*;

fn schedule(total_rewards: u128, decay_blocks: u64) -> IssuanceSchedule {
    IssuanceSchedule {
        total_rewards: Amount(total_rewards),
        decay_blocks: NonZeroU64::new(decay_blocks).unwrap(),
    }
}

#[test]
fn genesis_mints_nothing() {
    let schedule = schedule(1_000_000, 10);
    assert_eq!(schedule.minted_by(Height(0)), Amount(0));
    assert_eq!(schedule.block_reward(Height(0)), Amount(0));
}

#[test]
fn the_first_blocks_mint_the_differences_of_the_sum() {
    // √(1/2) = 0.70710678…, √(1/3) = 0.57735026…, √(1/4) = 1/2, of a total of a million.
    let schedule = schedule(1_000_000, 1);
    assert_eq!(schedule.minted_by(Height(1)), Amount(292_894));
    assert_eq!(schedule.minted_by(Height(2)), Amount(422_650));
    assert_eq!(schedule.minted_by(Height(3)), Amount(500_000));
    assert_eq!(schedule.block_reward(Height(1)), Amount(292_894));
    assert_eq!(schedule.block_reward(Height(2)), Amount(129_756));
    assert_eq!(schedule.block_reward(Height(3)), Amount(77_350));
}

#[test]
fn a_longer_decay_period_mints_the_same_sum_later() {
    // The sum depends on the height in decay periods alone.
    let schedule = schedule(1_000_000, 50);
    assert_eq!(schedule.minted_by(Height(50)), Amount(292_894));
    assert_eq!(schedule.minted_by(Height(150)), Amount(500_000));
    // 1 − √(50/51) = 0.00985245….
    assert_eq!(schedule.block_reward(Height(1)), Amount(9_853));
}

#[test]
fn the_largest_parameters_stay_within_the_total() {
    let total_rewards = u128::MAX;
    // The slowest schedule: after `u64::MAX` blocks the ratio is a half.
    let slowest = schedule(total_rewards, u64::MAX);
    assert_eq!(slowest.minted_by(Height(0)), Amount(0));
    // (2^128 − 1) × (1 − √(1/2)), to within the 2^32 base units that a root of 96 fraction
    // bits leaves of a total of 2^128: the value this computation gives.
    assert_eq!(
        slowest.minted_by(Height(u64::MAX)),
        Amount(99_666_397_752_933_951_918_340_834_956_110_987_264)
    );
    // The fastest: the root after `u64::MAX` blocks is 2^-32, so 2^96 of 2^128 is not minted.
    let fastest = schedule(total_rewards, 1);
    assert_eq!(
        fastest.minted_by(Height(u64::MAX)),
        Amount(total_rewards - ((1 << 96) - 1))
    );
    assert_eq!(fastest.block_reward(Height(u64::MAX)), Amount(0));
}

#[test]
fn integer_sqrt_rounds_down() {
    for (square, root) in [(0_u64, 0_u64), (1, 1), (3, 1), (4, 2), (99, 9), (100, 10)] {
        assert_eq!(integer_sqrt(U256::from(square)), U256::from(root));
    }
    assert_eq!(integer_sqrt(U256::MAX), U256::MAX >> 128);
}

proptest! {
    #[test]
    fn integer_sqrt_is_the_largest_root(square in any::<[u64; 4]>()) {
        let square = U256::from_limbs(square);
        let root = integer_sqrt(square);
        prop_assert!(root * root <= square);
        // The next whole number squares past it, or past 256 bits.
        let next = root + U256::ONE;
        prop_assert!(next.checked_mul(next).is_none_or(|next_square| next_square > square));
    }

    #[test]
    fn the_sum_grows_with_the_height_and_stays_within_the_total(
        total_rewards in any::<u128>(),
        decay_blocks in 1..=u64::MAX,
        height in 0..u64::MAX,
    ) {
        let schedule = schedule(total_rewards, decay_blocks);
        let minted = schedule.minted_by(Height(height));
        let minted_by_child = schedule.minted_by(Height(height + 1));
        prop_assert!(minted <= minted_by_child);
        prop_assert!(minted_by_child <= Amount(total_rewards));
        prop_assert_eq!(
            schedule.block_reward(Height(height + 1)),
            Amount(minted_by_child.0 - minted.0)
        );
    }

    #[test]
    fn exact_roots_mint_exact_shares(
        total_rewards in any::<u128>(),
        decay_blocks in 1..=u64::MAX / 63,
    ) {
        // At 3, 15 and 63 decay periods the root is 1/2, 1/4 and 1/8: the part not minted
        // is the total shifted, rounded down.
        let schedule = schedule(total_rewards, decay_blocks);
        for (periods, shift) in [(3, 1), (15, 2), (63, 3)] {
            prop_assert_eq!(
                schedule.minted_by(Height(periods * decay_blocks)),
                Amount(total_rewards - (total_rewards >> shift))
            );
        }
    }

    #[test]
    fn the_rewards_of_a_chain_add_up_to_the_sum_at_its_head(
        total_rewards in any::<u128>(),
        decay_blocks in 1..=1_000_u64,
        head in 0..200_u64,
    ) {
        let schedule = schedule(total_rewards, decay_blocks);
        let rewards: u128 = (0..=head)
            .map(|height| schedule.block_reward(Height(height)).0)
            .sum();
        prop_assert_eq!(Amount(rewards), schedule.minted_by(Height(head)));
    }
}

#[test]
fn a_total_of_one_base_unit_is_minted_whole_by_the_first_block() {
    // The part not minted, √(1/2) of a base unit, rounds down to none.
    let schedule = schedule(1, 1);
    assert_eq!(schedule.block_reward(Height(1)), Amount(1));
    assert_eq!(schedule.block_reward(Height(2)), Amount(0));
    assert_eq!(schedule.minted_by(Height(u64::MAX)), Amount(1));
}
