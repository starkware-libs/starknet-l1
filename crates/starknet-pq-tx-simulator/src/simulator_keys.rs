//! The keys the transaction simulator starts from: its source account's, and where the seeds of
//! every other key it uses come from.

use core::fmt;
use std::path::Path;
use std::sync::Arc;

use starknet_pq_devnet::chain_params::{ChainParams, FundedAccounts, SIMULATOR_SOURCE, SeedSource};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_key_file::{AccountKeyFile, KeyFileError};
use starknet_pq_ledger_core::{Address, SigningKey};
use zeroize::Zeroizing;

/// The keys of one simulator. Secret when they come from a key file.
pub(crate) struct SimulatorKeys {
    /// The key of the genesis account that funds the simulator's distributors.
    pub(crate) source: Arc<SigningKey>,
    /// The seeds of the simulator's workers, their recovery keys and its distributors.
    pub(crate) seeds: Arc<SeedSource>,
}

impl SimulatorKeys {
    /// The key in the file at `source_key_file`, whose seed is then the secret of
    /// [`Self::seeds`]; without a file, on a devnet, the keys anyone can derive
    /// from `params`.
    ///
    /// # Errors
    ///
    /// No file on the testnet, whose genesis funds no key anyone can derive; or the file does not
    /// hold a key, or holds one of another account than the one the genesis of
    /// `network` funds for the simulator.
    pub(crate) fn load(
        source_key_file: Option<&Path>,
        network: NetworkChoice,
        params: &ChainParams,
    ) -> Result<Self, SourceKeyError> {
        let Some(source_key_file) = source_key_file else {
            return match network {
                NetworkChoice::Testnet => Err(SourceKeyError::RequiredOnTestnet),
                NetworkChoice::Devnet => Ok(Self {
                    source: FundedAccounts::new(params).shared_key(SIMULATOR_SOURCE),
                    seeds: Arc::new(SeedSource::Public),
                }),
            };
        };
        let key_file = AccountKeyFile::read(source_key_file).map_err(SourceKeyError::KeyFile)?;
        let source = key_file.signing_key();
        let address = source.address();
        let (source_address, _) = network.genesis_accounts(params)[SIMULATOR_SOURCE];
        if address != source_address {
            return Err(SourceKeyError::NotTheSource {
                address,
                source_address,
            });
        }
        let secret = Zeroizing::new(key_file.seed().to_vec());
        Ok(Self {
            source: Arc::new(source),
            seeds: Arc::new(SeedSource::Secret(secret)),
        })
    }
}

/// Why the simulator refused its source key. No message of it shows the key or any of the file's
/// text.
#[derive(Debug)]
pub(crate) enum SourceKeyError {
    /// The testnet's simulator was given no key file.
    RequiredOnTestnet,
    /// The file does not hold a key.
    KeyFile(KeyFileError),
    /// The key is not the one of the account the genesis funds for the simulator.
    NotTheSource {
        /// The address of the key in the file.
        address: Address,
        /// The address of the simulator's account in the genesis.
        source_address: Address,
    },
}

impl fmt::Display for SourceKeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiredOnTestnet => formatter.write_str(
                "the testnet's simulator needs the private key of its genesis account: give its file \
                 with --source-key-file",
            ),
            Self::KeyFile(error) => write!(formatter, "the simulator's source key: {error}"),
            Self::NotTheSource {
                address,
                source_address,
            } => write!(
                formatter,
                "the source key file holds the key of {address}, but this network's genesis funds \
                 the simulator at {source_address}"
            ),
        }
    }
}

impl std::error::Error for SourceKeyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::KeyFile(error) => Some(error),
            Self::RequiredOnTestnet | Self::NotTheSource { .. } => None,
        }
    }
}

#[cfg(test)]
#[path = "simulator_keys_test.rs"]
mod simulator_keys_test;
