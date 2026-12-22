use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasAmount};

use starknet_pq_p2p::storage::BlockStatus;
use starknet_pq_p2p::units::Height;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

use super::*;

/// 0xffff * 2^208, the target of Bitcoin's first block.
const START_BITS: u32 = 0x1d00_ffff;
/// A target other than the one the network started at: twice it.
const EASED_BITS: u32 = 0x1d01_fffe;
/// A quarter of the eased target, 0x7fff80 * 2^200: exact in the compact form.
const TIGHTENED_BITS: u32 = 0x1c7f_ff80;

fn target(bits: u32) -> CompactTarget {
    CompactTarget::from_bits(bits).expect("a canonical target in range")
}

fn rules(difficulty_adjustment: Option<DifficultyAdjustment>) -> DevnetRules {
    DevnetRules {
        chain_id: ChainId(0x5350),
        start_target: target(START_BITS),
        difficulty_adjustment,
        reward: Amount(1_000_000),
    }
}

/// A header at `height` carrying `target`, 60 seconds a block after second 1000.
fn stored(height: u64, target: CompactTarget) -> StoredHeader {
    StoredHeader {
        header: BlockHeader {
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
    }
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
            fixed.next_target(&parent, &no_ancestor),
            Some(target(START_BITS))
        );
    }
}

#[test]
fn an_adjusted_difficulty_gives_every_block_the_target_of_the_adjustment() {
    let adjustment = DifficultyAdjustment {
        block_interval_secs: 60,
        period_blocks: 4,
    };
    let adjusted = rules(Some(adjustment));
    // Blocks 0 to 4 at the eased target, on time, each the parent of the next by the hash
    // `stored` gives it; the adjustment walks them.
    let chain: Vec<StoredHeader> = (0..=4)
        .map(|height| stored(height, target(EASED_BITS)))
        .collect();
    let ancestor = |hash: BlockHash| {
        chain
            .iter()
            .find(|stored| {
                BlockHash::from([u8::try_from(stored.height.0 + 1).unwrap(); 32]) == hash
            })
            .copied()
    };
    for parent in &chain {
        assert_eq!(
            adjusted.next_target(parent, &ancestor),
            adjustment.next_target(parent, &ancestor)
        );
    }
    // Inside a period that is the parent's target, not the start one.
    assert_eq!(
        adjusted.next_target(&chain[2], &ancestor),
        Some(target(EASED_BITS))
    );
    // At the end of the first period, three on-time intervals keep it.
    assert_eq!(
        adjusted.next_target(&chain[4], &ancestor),
        Some(target(EASED_BITS))
    );
    // A period that took no time tightens it: the child of block 4 stamped as block 1 is.
    let burst = StoredHeader {
        header: BlockHeader {
            timestamp: chain[1].header.timestamp,
            ..chain[4].header
        },
        ..chain[4]
    };
    assert_eq!(
        adjusted.next_target(&burst, &ancestor),
        Some(target(TIGHTENED_BITS))
    );
}

#[test]
fn the_reward_is_constant() {
    let rules = rules(None);
    let empty = stored(5, target(START_BITS)).header;
    let full = BlockHeader {
        gas_used: BLOCK_GAS_LIMIT,
        ..empty
    };
    assert_eq!(rules.block_reward(&empty), Amount(1_000_000));
    assert_eq!(rules.block_reward(&full), Amount(1_000_000));
}
