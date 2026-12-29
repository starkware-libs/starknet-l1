use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasAmount};
use std::num::NonZeroU64;

use starknet_pq_p2p::storage::{Arrival, BlockStatus};
use starknet_pq_p2p::units::Height;
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

use super::*;

/// 0xffff * 2^208, the target of Bitcoin's first block.
const START_BITS: u32 = 0x1d00_ffff;
/// A target other than the one the network started at: twice it.
const EASED_BITS: u32 = 0x1d01_fffe;
/// Half the start target, 0x7fff80 * 2^200: exact in the compact form.
const TIGHTENED_BITS: u32 = 0x1c7f_ff80;

fn target(bits: u32) -> CompactTarget {
    CompactTarget::from_bits(bits).expect("a canonical target in range")
}

fn rules(difficulty_adjustment: Option<DifficultyAdjustment>) -> DevnetRules {
    DevnetRules {
        difficulty_adjustment,
        issuance_schedule: IssuanceSchedule {
            total_rewards: Amount(1_000_000),
            decay_blocks: NonZeroU64::new(1).unwrap(),
        },
    }
}

fn genesis() -> GenesisParams {
    GenesisParams {
        timestamp: 1_000,
        difficulty_target: target(START_BITS),
    }
}

/// A header at `height` carrying `target`, 60 seconds a block after second 1000.
fn stored(height: u64, target: CompactTarget) -> StoredHeader {
    StoredHeader {
        header: BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash::from([u8::try_from(height).unwrap(); 32]),
            height: Height(height),
            tx_list_commitment: starknet_pq_p2p::hash::Digest::default(),
            release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
            gas_used: GasAmount(0),
            reward_address: starknet_pq_p2p::hash::Address::default(),
            timestamp: 1_000 + 60 * height,
            difficulty_target: target,
        },
        height: Height(height),
        total_work: Work::ZERO,
        status: BlockStatus::Stored,
        arrival: Arrival::GENESIS,
        validated_secs: Some(0),
    }
}

#[test]
fn genesis_encodes_the_schedule_then_the_optional_adjustment_in_seconds() {
    let mut expected = vec![1]; // Inverse square root.
    expected.extend(1_000_000_u128.to_le_bytes());
    expected.extend(1_u64.to_le_bytes());
    let mut fixed_bytes = Vec::new();
    rules(None).encode_genesis_rules(&mut fixed_bytes);
    assert_eq!(fixed_bytes, [expected.as_slice(), &[0]].concat());

    let mut adjusted_bytes = Vec::new();
    rules(Some(DifficultyAdjustment {
        block_interval_secs: 60,
        half_life_secs: NonZeroU64::new(3_600).unwrap(),
    }))
    .encode_genesis_rules(&mut adjusted_bytes);
    expected.push(1);
    expected.extend(60_u64.to_le_bytes());
    expected.extend(3_600_u64.to_le_bytes());
    assert_eq!(adjusted_bytes, expected);
}

#[test]
fn a_fixed_difficulty_gives_every_block_the_start_target() {
    let fixed = rules(None);
    let no_ancestor = |_| None;
    // Whatever the parent's height and target.
    for parent in [
        stored(0, target(START_BITS)),
        stored(7, target(EASED_BITS)),
        stored(60, target(EASED_BITS)),
    ] {
        assert_eq!(
            fixed.next_target(genesis(), &parent, &no_ancestor),
            Some(target(START_BITS))
        );
    }
}

#[test]
fn an_adjusted_difficulty_moves_the_start_target_and_not_the_parents() {
    // `stored` puts a block every 60 seconds after second 1000, on this schedule.
    let adjusted = rules(Some(DifficultyAdjustment {
        block_interval_secs: 60,
        half_life_secs: NonZeroU64::new(240).unwrap(),
    }));
    let no_ancestor = |_| None;
    for height in 0..=4 {
        assert_eq!(
            adjusted.next_target(genesis(), &stored(height, target(EASED_BITS)), &no_ancestor),
            Some(target(START_BITS)),
            "height {height}"
        );
    }
    // Block 4 stamped with the genesis time is a half-life ahead of its schedule.
    let on_time = stored(4, target(EASED_BITS));
    let ahead = StoredHeader {
        header: BlockHeader {
            timestamp: 1_000,
            ..on_time.header
        },
        ..on_time
    };
    assert_eq!(
        adjusted.next_target(genesis(), &ahead, &no_ancestor),
        Some(target(TIGHTENED_BITS))
    );
}

#[test]
fn the_reward_is_the_schedule_s_at_the_header_s_height() {
    let rules = rules(None);
    // Of a million, with a decay period of one block: √(1/2) and √(1/4) of it are not
    // minted after blocks 1 and 3.
    let first = stored(1, target(START_BITS)).header;
    assert_eq!(rules.block_reward(&first), Amount(292_894));
    let third = stored(3, target(START_BITS)).header;
    assert_eq!(rules.block_reward(&third), Amount(77_350));
    // Whatever the block holds.
    let full = BlockHeader {
        gas_used: BLOCK_GAS_LIMIT,
        ..third
    };
    assert_eq!(rules.block_reward(&full), Amount(77_350));
}
