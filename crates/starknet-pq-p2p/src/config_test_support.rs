use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasPrice};

use super::*;
use crate::pruning::PruneBatchTxs;
use crate::retention::Retention;
use crate::transaction::test_support::TEST_SCHEME;

pub(crate) const MAX_PRICE: u128 = 1_000;

pub(crate) fn fee_params() -> FeeParams {
    FeeParams::new(GasPrice(1), GasPrice(MAX_PRICE)).unwrap()
}

pub(crate) fn delay_params() -> DelayParams {
    DelayParams::new(BLOCK_GAS_LIMIT).expect("a full block covers the heaviest delayed transfer")
}

/// A config for tests: a pool peer, no producer, the easiest target, an empty genesis
/// state.
pub(crate) fn config() -> NodeConfig {
    NodeConfig {
        chain_id: ChainId::DEVNET,
        relay_txs: true,
        upgrades: Upgrades::LAUNCH_ALONE,
        min_version: ProtocolVersion::V1,
        max_version: ProtocolVersion::V1,
        // Stamped before the clock of the tests, so that a block stamped at it is valid.
        genesis: GenesisParams {
            timestamp: 1_600_000_000,
            difficulty_target: CompactTarget::EASIEST,
        },
        genesis_accounts: Vec::new(),
        signature_schemes: SchemeSet::single(TEST_SCHEME),
        block_gas_limit: MAX_TX_GAS,
        fee_params: fee_params(),
        delay_params: delay_params(),
        max_txs_per_block: 8,
        max_headers_per_reply: 3,
        max_pending_headers_per_peer: 6,
        max_blocks_in_flight_per_peer: 2,
        max_sync_txs_per_pass: 4_096,
        max_pending_blocks_per_peer: 8,
        max_held_bytes: 1 << 20,
        block_interval_secs: 10,
        max_future_timestamp_secs: 60,
        pending_forget_intervals: 3,
        pool_limits: PoolLimits {
            max_txs: 8,
            max_bytes: 1 << 20,
        },
        pool_tx_ttl_secs: 3_600,
        replace_bump_percent: 10,
        account_cache_size: 1_024,
        request_timeout_secs: 5,
        inbound_tx_request_delay_millis: 300,
        inbound_tx_wait_secs: 0,
        max_tx_requests_in_flight_per_peer: 256,
        max_tx_announces_tracked_per_peer: 4_096,
        invalid_cache_size: 16,
        known_inventory_size: 64,
        producer: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}
