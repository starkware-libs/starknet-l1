use std::collections::HashSet;

use starknet_pq_ledger_core::{BLOCK_GAS_LIMIT, GasPrice, MAX_TX_GAS};

use super::test_support::config;
use super::*;
use crate::candidate_book::{CandidateCap, CandidateRefreshSecs};
use crate::transaction::test_support::address;

#[test]
fn default_test_config_is_valid() {
    assert_eq!(config().validate(), Ok(()));
}

#[test]
fn the_execution_params_match_the_config() {
    let delay_params = DelayParams::new(BLOCK_GAS_LIMIT)
        .expect("a full block covers the heaviest delayed transfer");
    let mut config = config();
    config.network = NetworkId(7);
    config.delay_params = delay_params;
    assert_eq!(
        config.execution_params(),
        ExecutionParams {
            network: NetworkId(7),
            signature_schemes: config.signature_schemes,
            fee_params: config.fee_params,
            delay_params,
        }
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
    // A lowest version above the highest.
    versions.min_version = ProtocolVersion(versions.max_version.0 + 1);
    assert_eq!(versions.validate(), Err(ConfigError::VersionRange));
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
        candidate_refresh: CandidateRefreshSecs::new(30).unwrap(),
        candidate_cap: CandidateCap::DEFAULT,
    });
    assert_eq!(
        producer.validate(),
        Err(ConfigError::Zero {
            what: "producer.rebuild_interval_secs"
        })
    );
    assert_eq!(
        ConfigError::VersionRange.to_string(),
        "min_version is above max_version"
    );
}

/// A config whose every field of the digest is set apart from the test default.
fn config_with_two_accounts_and_two_schemes() -> NodeConfig {
    let mut config = config();
    config.network = NetworkId(0x0102_0304_0506_0708);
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
    let mut preimage = vec![8, 7, 6, 5, 4, 3, 2, 1];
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
        "f1f4193a918ee692fe753e52ad28a922fd61abdbcc46af56b5fbcd1ed1d0dca1"
    );
}

#[test]
fn test_genesis_header_carries_the_config_digest_and_the_genesis_params() {
    let config = config_with_two_accounts_and_two_schemes();
    assert_eq!(
        config.genesis_header(),
        BlockHeader {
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

#[test]
fn test_genesis_hash_differs_for_every_change_to_state_or_rules() {
    let base = config_with_two_accounts_and_two_schemes();
    let changes: [fn(&mut NodeConfig); 12] = [
        |_| {},
        |config| config.network = NetworkId(1),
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
