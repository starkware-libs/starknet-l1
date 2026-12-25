use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, DelayParams, FeeParams, GasPrice};
use starknet_pq_p2p::config::{GenesisParams, NodeConfig};
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, ProtocolVersion};
use starknet_pq_p2p::upgrades::Upgrades;
use starknet_pq_pow::compact_target::CompactTarget;

pub(super) const NETWORK: ChainId = ChainId::from_static("DEV_7");

pub(super) fn default_node_config() -> NodeConfig {
    NodeConfig {
        chain_id: NETWORK,
        relay_txs: true,
        upgrades: Upgrades::LAUNCH_ALONE,
        min_version: ProtocolVersion::V1,
        max_version: ProtocolVersion::V1,
        genesis: GenesisParams {
            timestamp: 1_700_000_000,
            difficulty_target: CompactTarget::EASIEST,
        },
        genesis_accounts: Vec::new(),
        signature_schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        block_gas_limit: BLOCK_GAS_LIMIT,
        fee_params: FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap(),
        delay_params: DelayParams::new(BLOCK_GAS_LIMIT)
            .expect("a full block covers the heaviest delayed transfer"),
        max_txs_per_block: 64,
        max_headers_per_reply: 100,
        max_pending_headers_per_peer: 200,
        max_blocks_in_flight_per_peer: 4,
        max_sync_txs_per_pass: 4_096,
        max_pending_blocks_per_peer: 64,
        max_held_bytes: 1 << 24,
        block_interval_secs: 10,
        max_future_timestamp_secs: 60,
        pending_forget_intervals: 6,
        pool_limits: PoolLimits {
            max_txs: 100,
            max_bytes: 1 << 24,
        },
        pool_tx_ttl_secs: 3_600,
        replace_bump_percent: 10,
        account_cache_size: 1_024,
        request_timeout_secs: 5,
        inbound_tx_request_delay_millis: 300,
        inbound_tx_wait_secs: 0,
        max_tx_requests_in_flight_per_peer: 256,
        max_tx_announces_tracked_per_peer: 4_096,
        invalid_cache_size: 64,
        known_inventory_size: 256,
        producer: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}
