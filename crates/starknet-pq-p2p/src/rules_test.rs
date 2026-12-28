use super::test_support::rules;
use super::*;
use crate::block::test_support::header;
use crate::storage::{Arrival, BlockStatus};
use crate::units::Height;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;

use starknet_pq_ledger_core::GasAmount;

#[test]
fn fixed_target_rules_keep_the_target() {
    let rules = FixedTargetRules {
        target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
        ..rules()
    };
    let parent = StoredHeader {
        header: header(BlockHash::default(), 0),
        height: Height(0),
        total_work: Work::from(1),
        status: BlockStatus::Stored,
        arrival: Arrival::GENESIS,
        validated_secs: Some(0),
    };
    assert_eq!(
        rules.next_target(&parent, &|_| None),
        Some(CompactTarget::from_bits(0x1d00_ffff).unwrap())
    );
}

#[test]
fn the_reward_is_constant() {
    let rules = rules();
    let block = BlockHeader {
        gas_used: GasAmount(30),
        ..header(BlockHash::default(), 0)
    };
    assert_eq!(rules.block_reward(&block), Amount(1_000_000));
    assert_eq!(
        rules.block_reward(&header(BlockHash::default(), 0)),
        Amount(1_000_000)
    );
}
