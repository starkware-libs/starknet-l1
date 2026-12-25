use std::collections::HashSet;

use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasPrice, MAX_TX_GAS};

use super::test_support::config;
use super::*;
use crate::candidate_book::CandidateCap;
use crate::transaction::test_support::address;
use crate::upgrades::test_support::{SECOND_UPGRADE, TWO_UPGRADES};
use crate::upgrades::{Upgrade, UpgradeId};

#[test]
fn default_test_config_is_valid() {
    assert_eq!(config().validate(), Ok(()));
}

#[test]
fn the_execution_params_match_the_config() {
    let delay_params = DelayParams::new(BLOCK_GAS_LIMIT)
        .expect("a full block covers the heaviest delayed transfer");
    let mut config = config();
    config.chain_id = ChainId::from_static("DEV_7");
    config.delay_params = delay_params;
    config.upgrades = TWO_UPGRADES;
    assert_eq!(
        config.execution_params(SECOND_UPGRADE.height),
        ExecutionParams {
            chain_id: ChainId::from_static("DEV_7"),
            signature_schemes: config.signature_schemes,
            unsafe_schemes: SECOND_UPGRADE.unsafe_schemes,
            fee_params: config.fee_params,
            delay_params,
        }
    );
}

#[test]
fn a_node_that_prunes_needs_a_batch_that_keeps_up_with_its_chain_s_full_blocks() {
    // Blocks of up to 40 transactions every 10 seconds add 4 a second.
    let on_chain = |retention: Retention, num_txs: usize| {
        let mut config = config();
        config.max_txs_per_block = 40;
        config.block_interval_secs = 10;
        config.retention = retention;
        // A bound built for a chain that adds fewer.
        config.prune_batch_txs = PruneBatchTxs::new(num_txs, 1, 10).unwrap();
        config.validate()
    };
    assert_eq!(on_chain(Retention::pruned(2), 4), Ok(()));
    assert_eq!(
        on_chain(Retention::pruned(2), 3),
        Err(ConfigError::PruneBatchTxs { value: 3, min: 4 })
    );
    assert_eq!(
        on_chain(Retention::archive(2), 3),
        Err(ConfigError::PruneBatchTxs { value: 3, min: 4 })
    );
    // A node that deletes nothing by depth never reads its bound.
    assert_eq!(on_chain(Retention::unpruned(), 3), Ok(()));
    assert_eq!(on_chain(Retention::full_archive(), 3), Ok(()));
    assert_eq!(
        ConfigError::PruneBatchTxs { value: 3, min: 4 }.to_string(),
        "prune_batch_txs 3 must be at least 4, the transactions the chain's full blocks add \
         each second"
    );
}

#[test]
fn invalid_configs_are_named() {
    let mut too_many = config();
    too_many.max_txs_per_block = MAX_TXS_PER_BLOCK_WIRE + 1;
    assert_eq!(
        too_many.validate(),
        Err(ConfigError::TxsPerBlock {
            value: MAX_TXS_PER_BLOCK_WIRE + 1
        })
    );
    let mut no_headers = config();
    no_headers.max_headers_per_reply = 0;
    assert_eq!(
        no_headers.validate(),
        Err(ConfigError::HeadersPerReply { value: 0 })
    );
    let mut versions = config();
    versions.upgrades = TWO_UPGRADES;
    assert_eq!(
        versions.validate(),
        Err(ConfigError::UpgradeNeedsNewerVersion {
            upgrade_id: SECOND_UPGRADE.id
        })
    );
    // A block holds the transaction with the most gas; a limit one below that holds no
    // such transaction, so no node runs with it.
    let mut block_gas = config();
    block_gas.block_gas_limit = MAX_TX_GAS;
    assert_eq!(block_gas.validate(), Ok(()));
    block_gas.block_gas_limit = GasAmount(MAX_TX_GAS.0 - 1);
    assert_eq!(
        block_gas.validate(),
        Err(ConfigError::BlockGasLimit {
            value: GasAmount(MAX_TX_GAS.0 - 1)
        })
    );
    // The last timestamp a block may carry is a genesis's too; the next second is not.
    let mut genesis = config();
    genesis.genesis.timestamp = MAX_BLOCK_TIMESTAMP;
    assert_eq!(genesis.validate(), Ok(()));
    genesis.genesis.timestamp = MAX_BLOCK_TIMESTAMP + 1;
    assert_eq!(
        genesis.validate(),
        Err(ConfigError::GenesisTimestamp {
            timestamp: MAX_BLOCK_TIMESTAMP + 1
        })
    );
    let mut zero = config();
    zero.request_timeout_secs = 0;
    assert_eq!(
        zero.validate(),
        Err(ConfigError::Zero {
            what: "request_timeout_secs"
        })
    );
    // On a node that prunes by depth too, whose batch bound is checked by dividing by it.
    let mut zero_interval = config();
    zero_interval.block_interval_secs = 0;
    zero_interval.retention = Retention::pruned(2);
    assert_eq!(
        zero_interval.validate(),
        Err(ConfigError::Zero {
            what: "block_interval_secs"
        })
    );
    for (what, set_to_zero) in [
        (
            "max_tx_requests_in_flight_per_peer",
            (|config| config.max_tx_requests_in_flight_per_peer = 0) as fn(&mut NodeConfig),
        ),
        ("max_tx_announces_tracked_per_peer", |config| {
            config.max_tx_announces_tracked_per_peer = 0;
        }),
    ] {
        let mut zero = config();
        set_to_zero(&mut zero);
        assert_eq!(zero.validate(), Err(ConfigError::Zero { what }));
    }
    let mut no_held_bytes = config();
    no_held_bytes.max_held_bytes = 0;
    assert_eq!(
        no_held_bytes.validate(),
        Err(ConfigError::Zero {
            what: "max_held_bytes"
        })
    );
    let mut producer = config();
    producer.producer = Some(ProducerConfig {
        maturity_secs: 0,
        rebuild_interval_secs: 0,
        candidate_cap: CandidateCap::DEFAULT,
    });
    assert_eq!(
        producer.validate(),
        Err(ConfigError::Zero {
            what: "producer.rebuild_interval_secs"
        })
    );
}

/// A config whose every field of the digest is set apart from the test default.
fn config_with_two_accounts_and_two_schemes() -> NodeConfig {
    let mut config = config();
    config.chain_id = ChainId::MAINNET;
    config.genesis_accounts = vec![(address(2), Amount(5)), (address(1), Amount(u128::MAX))];
    config.signature_schemes = SchemeSet::new(&[
        SignatureScheme::SlhBlake2s128f,
        SignatureScheme::SlhDsaSha2_128s,
    ])
    .unwrap();
    config.block_gas_limit = GasAmount(MAX_TX_GAS.0 + 1);
    config.max_txs_per_block = 0x0a0b;
    config
}

#[test]
fn test_genesis_config_digest_hashes_the_documented_preimage() {
    let config = config_with_two_accounts_and_two_schemes();
    let mut preimage = b"SNL1_MAINNET".to_vec();
    preimage.resize(32, 0);
    // The accounts in the list's order, not in address order.
    preimage.extend([2, 0, 0, 0]);
    preimage.extend(address(2).as_bytes());
    preimage.extend(5u128.to_le_bytes());
    preimage.extend(address(1).as_bytes());
    preimage.extend([0xff; 16]);
    // The schemes in tag order, not in the order given: SLH-DSA-SHA2-128s is 1,
    // SLH-BLAKE2s-128f is 3.
    preimage.extend([2, 0, 0, 0, 1, 3]);
    preimage.extend((MAX_TX_GAS.0 + 1).to_le_bytes());
    preimage.extend(1_u128.to_le_bytes());
    preimage.extend(1_000_u128.to_le_bytes());
    preimage.extend(config.delay_params.encode());
    preimage.extend([0x0b, 0x0a, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        config.genesis_config_digest(),
        LedgerHasher::hash(GENESIS_CONFIG_TAG, &preimage)
    );
    assert_eq!(GENESIS_CONFIG_TAG.as_str(), "SNPQ/GENESIS-CONFIG/v0");
    assert_eq!(
        config.genesis_config_digest().to_string(),
        "184da98d711141c40a1d5d2e35eaa7c21956159e9cfd850670217a7ce2d0a501"
    );
}

#[test]
fn test_genesis_header_carries_the_config_digest_and_the_genesis_params() {
    let config = config_with_two_accounts_and_two_schemes();
    assert_eq!(
        config.genesis_header(),
        BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash::default(),
            height: Height::GENESIS,
            tx_list_commitment: tx_list_root(&[]),
            release_commitment: release_commitment(&[]),
            gas_used: GasAmount(0),
            reward_address: Address(config.genesis_config_digest()),
            timestamp: 1_600_000_000,
            difficulty_target: CompactTarget::EASIEST,
        }
    );
}

/// The upgrades of a network whose launch has another ID.
const OTHER_LAUNCH: Upgrades = Upgrades::new(&[Upgrade {
    id: UpgradeId([1, 2, 3, 4]),
    ..Upgrade::LAUNCH
}]);

#[test]
fn test_genesis_hash_differs_for_every_change_to_state_or_rules() {
    let base = config_with_two_accounts_and_two_schemes();
    let changes: [fn(&mut NodeConfig); 13] = [
        |_| {},
        |config| config.upgrades = OTHER_LAUNCH,
        |config| config.chain_id = ChainId::DEVNET,
        |config| config.genesis_accounts[0].1 = Amount(6),
        |config| config.genesis_accounts[0].0 = address(3),
        |config| config.genesis_accounts.reverse(),
        |config| {
            config.genesis_accounts.pop();
        },
        |config| config.signature_schemes = SchemeSet::single(SignatureScheme::SlhBlake2s128f),
        |config| config.block_gas_limit = GasAmount(MAX_TX_GAS.0 + 2),
        |config| config.fee_params = FeeParams::new(GasPrice(2), GasPrice(1_000)).unwrap(),
        |config| config.fee_params = FeeParams::new(GasPrice(1), GasPrice(1_001)).unwrap(),
        |config| config.delay_params = DelayParams::new(GasAmount(BLOCK_GAS_LIMIT.0 + 1)).unwrap(),
        |config| config.max_txs_per_block = 0x0a0c,
    ];
    let genesis_hashes: HashSet<BlockHash> = changes
        .iter()
        .map(|change| {
            let mut config = base.clone();
            change(&mut config);
            config.genesis_header().hash()
        })
        .collect();
    assert_eq!(genesis_hashes.len(), changes.len());
}

#[test]
fn a_later_upgrade_does_not_change_the_genesis_hash() {
    let mut upgraded_config = config();
    upgraded_config.upgrades = TWO_UPGRADES;
    assert_eq!(upgraded_config.genesis_header(), config().genesis_header());
}

#[test]
fn test_genesis_hash_ignores_what_a_node_picks_for_itself() {
    let base = config_with_two_accounts_and_two_schemes();
    let mut own = base.clone();
    own.relay_txs = !base.relay_txs;
    own.max_headers_per_reply += 1;
    own.pool_limits.max_txs += 1;
    own.block_interval_secs += 1;
    own.max_future_timestamp_secs += 1;
    own.replace_proven_signatures = !base.replace_proven_signatures;
    own.checkpoint_cap = Some(CheckpointCap::new(2).unwrap());
    assert_eq!(own.genesis_header(), base.genesis_header());
}
