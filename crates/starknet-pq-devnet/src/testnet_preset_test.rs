use starknet_pq_p2p::hash::BlockHash;

use super::*;
use crate::chain_params::{FUNDED_BALANCE, FundedAccounts};

#[test]
fn the_preset_has_the_pinned_genesis_hash() {
    assert_eq!(
        TESTNET_PARAMS
            .genesis_header(TESTNET_GENESIS_ACCOUNTS.to_vec())
            .hash(),
        TESTNET_GENESIS_HASH
    );
}

#[test]
fn the_preset_funds_the_faucet_and_the_simulator() {
    let derived = FundedAccounts::new(&TESTNET_PARAMS).genesis_accounts();
    assert_eq!(TESTNET_GENESIS_ACCOUNTS.to_vec(), derived);
    for (_, balance) in TESTNET_GENESIS_ACCOUNTS {
        assert_eq!(balance, FUNDED_BALANCE);
    }
}

#[test]
fn another_genesis_hash_is_refused() {
    assert_eq!(
        check_genesis_hash(TESTNET_GENESIS_HASH, BlockHash::default()),
        Err(WrongGenesis {
            expected: TESTNET_GENESIS_HASH,
            actual: BlockHash::default(),
        })
    );
    assert_eq!(
        check_genesis_hash(TESTNET_GENESIS_HASH, TESTNET_GENESIS_HASH),
        Ok(())
    );
}

#[test]
fn testnet_block_limits_are_pinned() {
    assert_eq!(TESTNET_PARAMS.block_gas_limit, GasAmount(30_000_000));
    assert_eq!(TESTNET_PARAMS.max_txs_per_block, 1_024);
}
