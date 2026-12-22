//! The testnet's genesis, compiled into the node: the network a node joins unless it is told to
//! join a development network (`--devnet`). The preset is literals, so a testnet node derives no
//! key, and it checks that the settings it was built with still give the genesis hash pinned
//! here.

use core::fmt;

use starknet_pq_ledger_core::{Amount, DelayParams, FeeParams, GasAmount, GasPrice};
use starknet_pq_p2p::hash::{Address, BlockHash, Digest};
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::units::NetworkId;

use crate::chain_params::{
    ChainParams, DEFAULT_BLOCK_INTERVAL_SECS, DIFFICULTY_PERIOD_BLOCKS, FUNDED_BALANCE,
    FundedAccounts,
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
    network: NetworkId(1),
    // Expected hashes per block at the start. About 20 seconds for three miners of 600,000
    // SHA-256d hashes per second each, one thread on a cloud core. Producers do not hash, so
    // their number does not count.
    difficulty: 36_000_000,
    fee_params: match FeeParams::new(GasPrice(10_000_000_000), GasPrice(200_000_000_000_000)) {
        Ok(params) => params,
        Err(_) => panic!("the testnet prices must be positive and ordered"),
    },
    block_gas_limit: GasAmount(30_000_000),
    delay_params: match DelayParams::new(GasAmount(30_000_000)) {
        Ok(params) => params,
        Err(_) => panic!("the testnet release budget must cover the heaviest transfer"),
    },
    max_txs_per_block: 1_024,
    schemes: SchemeSet::all(),
    block_interval_secs: DEFAULT_BLOCK_INTERVAL_SECS,
    difficulty_period_blocks: Some(DIFFICULTY_PERIOD_BLOCKS),
};

/// What the testnet's genesis funds: the demo faucet, then the transaction simulator's source.
/// Anyone can derive their keys (`starknet-pq-devnet-accounts`).
pub const TESTNET_GENESIS_ACCOUNTS: [(Address, Amount); 2] = [
    (
        Address(Digest([
            0x22, 0x6b, 0x2d, 0xb3, 0x89, 0x68, 0xce, 0x2e, 0x5b, 0x65, 0x3e, 0x85, 0x95, 0xc0,
            0x52, 0xf8, 0x22, 0x90, 0x0e, 0xf2, 0xe2, 0xa0, 0x43, 0xcd, 0xf7, 0x4c, 0xbd, 0xa6,
            0xb5, 0x79, 0x80, 0x06,
        ])),
        FUNDED_BALANCE,
    ),
    (
        Address(Digest([
            0x11, 0x76, 0x16, 0xb2, 0x1a, 0x68, 0xd9, 0x49, 0xf5, 0x81, 0x3f, 0x8b, 0x75, 0x89,
            0xc4, 0x6a, 0x01, 0x0a, 0x69, 0xfc, 0xf8, 0x78, 0x6a, 0xe3, 0xb0, 0xfc, 0x18, 0x4a,
            0xd4, 0x56, 0x3a, 0xef,
        ])),
        FUNDED_BALANCE,
    ),
];

/// The hash of the testnet's genesis header.
pub const TESTNET_GENESIS_HASH: BlockHash = BlockHash(Digest([
    0xa7, 0xfd, 0x7c, 0xa2, 0x77, 0xdc, 0x05, 0x6f, 0xed, 0x5a, 0x63, 0xd0, 0x39, 0xa3, 0x4d, 0xe8,
    0x04, 0xbe, 0x5f, 0xa2, 0x74, 0x1b, 0xeb, 0x34, 0x47, 0x79, 0x2f, 0x09, 0xa1, 0xb5, 0x92, 0xf1,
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
/// hash alone would not refuse them all: it does not cover the block interval or the
/// difficulty adjustment.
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
