//! The testnet's genesis, compiled into the node: the network a node joins unless it is told to
//! join a development network (`--devnet`). The funded addresses are literals, so a testnet
//! node derives no keys. It checks its settings against the pinned genesis hash.

use core::fmt;

use starknet_pq_ledger_core::{Amount, BLOCK_GAS_LIMIT, MAX_TXS_PER_BLOCK};
use starknet_pq_p2p::hash::{Address, BlockHash, Digest};
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_p2p::upgrades::Upgrades;

use crate::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, DEFAULT_DELAY_PARAMS, DEFAULT_FEE_PARAMS,
    DIFFICULTY_HALF_LIFE_BLOCKS, FUNDED_BALANCE, FundedAccounts,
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
    // A placeholder, to be replaced by the launch time with [`TESTNET_GENESIS_HASH`] before the
    // testnet starts: the difficulty counts the blocks due since it, so a network that starts on
    // a time long past mines at almost no difficulty.
    genesis_timestamp: 1_762_000_000,
    // Expected hashes per block at the start. About 20 seconds for three miners of 600,000
    // SHA-256d hashes per second each, one thread on a cloud core. Producers do not hash, so
    // their number does not count.
    difficulty: 36_000_000,
    fee_params: DEFAULT_FEE_PARAMS,
    block_gas_limit: BLOCK_GAS_LIMIT,
    delay_params: DEFAULT_DELAY_PARAMS,
    max_txs_per_block: MAX_TXS_PER_BLOCK,
    schemes: SchemeSet::all(),
    block_interval_secs: DEFAULT_BLOCK_INTERVAL_SECS,
    difficulty_half_life_blocks: Some(DIFFICULTY_HALF_LIFE_BLOCKS),
};

/// What the testnet's genesis funds: the demo faucet, then the transaction simulator's source.
/// Anyone can derive their keys (`starknet-pq-devnet-accounts`).
pub const TESTNET_GENESIS_ACCOUNTS: [(Address, Amount); 2] = [
    (
        Address(Digest([
            0x9d, 0x2d, 0xb9, 0x10, 0x1b, 0xae, 0x6f, 0x23, 0xfc, 0x05, 0x19, 0xea, 0xde, 0xde,
            0xcd, 0x7a, 0x48, 0xac, 0x63, 0xfe, 0x30, 0x27, 0x00, 0x2f, 0x0b, 0x53, 0x83, 0x78,
            0xc5, 0x54, 0x33, 0x84,
        ])),
        FUNDED_BALANCE,
    ),
    (
        Address(Digest([
            0x58, 0x8e, 0x4c, 0xbe, 0xe2, 0xb9, 0xff, 0xf0, 0xf7, 0x57, 0x5c, 0x63, 0xfc, 0x23,
            0x5e, 0xe9, 0xa7, 0x2e, 0xf3, 0xb3, 0x90, 0x53, 0xee, 0x6c, 0xbb, 0xcb, 0x45, 0xfc,
            0x9c, 0xae, 0x2c, 0xc4,
        ])),
        FUNDED_BALANCE,
    ),
];

/// The hash of the testnet's genesis header.
pub const TESTNET_GENESIS_HASH: BlockHash = BlockHash(Digest([
    0x68, 0x11, 0x59, 0x64, 0x76, 0xb9, 0xa2, 0xbf, 0xac, 0xc7, 0xc2, 0x99, 0x2d, 0xe4, 0x2f, 0x08,
    0x06, 0x3f, 0xe6, 0xf6, 0x16, 0x5d, 0x98, 0x68, 0x38, 0xca, 0xfa, 0x61, 0x61, 0xe2, 0x50, 0xc3,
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
