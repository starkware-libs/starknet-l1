use starknet_pq_ledger_core::to_prefixed_hex;
use starknet_pq_p2p::hash::BlockHash;

use super::*;
use crate::chain_params::{DEVNET_PARAMS, FundedAccounts, SIMULATOR_SOURCE};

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
fn the_preset_funds_the_faucet_the_simulator_and_the_treasury() {
    let addresses =
        TESTNET_GENESIS_ACCOUNTS.map(|(address, _)| to_prefixed_hex(address.0.0.as_slice()));
    assert_eq!(
        addresses,
        [
            "0x7227c6a54a37ad6c50727ed23538c9e8f4642e7b850dfea1ddedf13e785ca61e",
            "0x639f2fed958bccdf113a2d72948582fb044798b8a564da92c6be484d98e23fcb",
            "0xe4812ece30df66871778c6fb01d54226dc0417b5f2433bbca12ad04f07fefe87",
        ]
    );
    assert_eq!(SIMULATOR_SOURCE, 1);
    for (_, balance) in TESTNET_GENESIS_ACCOUNTS {
        assert_eq!(balance, Amount(10_u128.pow(27)));
    }
}

#[test]
fn no_account_of_the_preset_has_a_key_anyone_can_derive() {
    // As many as the demo wallet takes for demo accounts.
    let public = FundedAccounts::derive(&TESTNET_PARAMS, 512, None);
    assert_eq!(public.len(), 512);
    for index in 0..public.len() {
        let public_address = public.address(index);
        assert!(
            TESTNET_GENESIS_ACCOUNTS
                .iter()
                .all(|(address, _)| *address != public_address),
            "the testnet funds public account {index}"
        );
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
fn test_network_presets_share_gas_budgets_slots_and_bid_bounds() {
    assert_eq!(
        TESTNET_PARAMS.block_gas_limit,
        DEVNET_PARAMS.block_gas_limit
    );
    assert_eq!(TESTNET_PARAMS.delay_params, DEVNET_PARAMS.delay_params);
    assert_eq!(
        TESTNET_PARAMS.max_txs_per_block,
        DEVNET_PARAMS.max_txs_per_block
    );
    assert_eq!(TESTNET_PARAMS.fee_params, DEVNET_PARAMS.fee_params);
}
