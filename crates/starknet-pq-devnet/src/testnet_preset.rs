//! The testnet's genesis, compiled into the node: the network a node joins unless it is told to
//! join a development network (`--devnet`). The funded addresses are literals, so a testnet
//! node derives no keys. It checks its settings against the pinned genesis hash.

use core::fmt;

use starknet_pq_ledger_core::{Amount, BLOCK_GAS_LIMIT, MAX_TXS_PER_BLOCK, UNIT_DECIMALS};
use starknet_pq_p2p::hash::{Address, BlockHash, Digest};
use starknet_pq_p2p::units::ChainId;
use starknet_pq_p2p::upgrades::Upgrades;

use crate::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, DEFAULT_DELAY_PARAMS, DEFAULT_FEE_PARAMS,
    DIFFICULTY_HALF_LIFE_BLOCKS, FundedAccounts,
};

/// Which network a node joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkChoice {
    /// The network of [`TESTNET_PARAMS`], with the genesis accounts of
    /// [`TESTNET_GENESIS_ACCOUNTS`].
    Testnet,
    /// A development network (`--devnet`): of the node's own parameters, funding the accounts
    /// whose keys anyone can derive from them.
    Devnet,
}

impl NetworkChoice {
    /// What the network's genesis funds, each account with its balance: the preset's for
    /// [`Self::Testnet`], deriving no key, else the funded accounts of `params`. The simulator's
    /// source is at [`SIMULATOR_SOURCE`](crate::chain_params::SIMULATOR_SOURCE).
    pub fn genesis_accounts(self, params: &ChainParams) -> Vec<(Address, Amount)> {
        match self {
            Self::Testnet => TESTNET_GENESIS_ACCOUNTS.to_vec(),
            Self::Devnet => FundedAccounts::new(params).genesis_accounts(),
        }
    }
}

/// The testnet's parameters.
pub const TESTNET_PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::TESTNET,
    upgrades: Upgrades::LAUNCH_ALONE,
    // When the testnet starts. Every restart of the testnet renews it, with
    // [`TESTNET_GENESIS_HASH`]: the difficulty counts the blocks due since it, so a network that
    // starts on a time long past mines at almost no difficulty.
    genesis_timestamp: 1_798_393_363,
    // Expected hashes per block at the start. About 20 seconds for three miners of 600,000
    // SHA-256d hashes per second each, one thread on a cloud core. Producers do not hash, so
    // their number does not count.
    difficulty: 36_000_000,
    fee_params: DEFAULT_FEE_PARAMS,
    block_gas_limit: BLOCK_GAS_LIMIT,
    delay_params: DEFAULT_DELAY_PARAMS,
    max_txs_per_block: MAX_TXS_PER_BLOCK,
    block_interval_secs: DEFAULT_BLOCK_INTERVAL_SECS,
    difficulty_half_life_blocks: Some(DIFFICULTY_HALF_LIFE_BLOCKS),
};

/// What each account of [`TESTNET_GENESIS_ACCOUNTS`] starts with: 1 billion STRK.
pub const TESTNET_FUNDED_BALANCE: Amount = Amount(1_000_000_000 * 10_u128.pow(UNIT_DECIMALS));

/// What the testnet's genesis funds. The keys were made in secret, unlike a devnet's, and only
/// their addresses are here.
pub const TESTNET_GENESIS_ACCOUNTS: [(Address, Amount); 3] = [
    // The faucet.
    (
        Address(Digest([
            0x72, 0x27, 0xc6, 0xa5, 0x4a, 0x37, 0xad, 0x6c, 0x50, 0x72, 0x7e, 0xd2, 0x35, 0x38,
            0xc9, 0xe8, 0xf4, 0x64, 0x2e, 0x7b, 0x85, 0x0d, 0xfe, 0xa1, 0xdd, 0xed, 0xf1, 0x3e,
            0x78, 0x5c, 0xa6, 0x1e,
        ])),
        TESTNET_FUNDED_BALANCE,
    ),
    // The transaction simulator's source, at `SIMULATOR_SOURCE`.
    (
        Address(Digest([
            0x63, 0x9f, 0x2f, 0xed, 0x95, 0x8b, 0xcc, 0xdf, 0x11, 0x3a, 0x2d, 0x72, 0x94, 0x85,
            0x82, 0xfb, 0x04, 0x47, 0x98, 0xb8, 0xa5, 0x64, 0xda, 0x92, 0xc6, 0xbe, 0x48, 0x4d,
            0x98, 0xe2, 0x3f, 0xcb,
        ])),
        TESTNET_FUNDED_BALANCE,
    ),
    // The bridge's treasury.
    (
        Address(Digest([
            0xe4, 0x81, 0x2e, 0xce, 0x30, 0xdf, 0x66, 0x87, 0x17, 0x78, 0xc6, 0xfb, 0x01, 0xd5,
            0x42, 0x26, 0xdc, 0x04, 0x17, 0xb5, 0xf2, 0x43, 0x3b, 0xbc, 0xa1, 0x2a, 0xd0, 0x4f,
            0x07, 0xfe, 0xfe, 0x87,
        ])),
        TESTNET_FUNDED_BALANCE,
    ),
];

/// The hash of the testnet's genesis header.
pub const TESTNET_GENESIS_HASH: BlockHash = BlockHash(Digest([
    0x5a, 0xa0, 0xd9, 0x95, 0x42, 0x49, 0x9e, 0x90, 0xf1, 0xe4, 0x53, 0xab, 0x70, 0x3c, 0x44, 0xa6,
    0xb3, 0xfa, 0x95, 0x2a, 0x43, 0xfd, 0x12, 0xe4, 0x98, 0xdc, 0xe2, 0x97, 0xb4, 0x82, 0x43, 0x70,
]));

/// Checks the genesis hash a node's settings give against the one it expects.
///
/// # Errors
///
/// The two hashes differ.
pub fn check_genesis_hash(expected: BlockHash, actual: BlockHash) -> Result<(), WrongGenesis> {
    if expected != actual {
        return Err(WrongGenesis { expected, actual });
    }
    Ok(())
}

/// A node asked to join the testnet with parameters other than [`TESTNET_PARAMS`]. The genesis
/// hash alone would not refuse them all: it does not cover the block interval, the difficulty
/// adjustment or a later upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotTestnetParams;

impl fmt::Display for NotTestnetParams {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a testnet node takes the testnet's parameters alone: other parameters are a \
             development network's",
        )
    }
}

impl std::error::Error for NotTestnetParams {}

/// The settings of a node give another genesis than the one it expects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrongGenesis {
    pub expected: BlockHash,
    pub actual: BlockHash,
}

impl fmt::Display for WrongGenesis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { expected, actual } = self;
        write!(
            formatter,
            "this build's testnet settings do not give the genesis it expects: {expected} \
             expected, {actual} from the settings"
        )
    }
}

impl std::error::Error for WrongGenesis {}

#[cfg(test)]
#[path = "testnet_preset_test.rs"]
mod testnet_preset_test;
