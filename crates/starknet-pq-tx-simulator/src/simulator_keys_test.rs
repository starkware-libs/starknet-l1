use std::collections::HashSet;
use std::fs;

use starknet_pq_devnet::chain_params::DEVNET_PARAMS;
use starknet_pq_devnet::testnet_preset::{TESTNET_GENESIS_ACCOUNTS, TESTNET_PARAMS};
use starknet_pq_devnet_accounts::{funded_account, funded_seed};
use starknet_pq_ledger_core::{ChainId, PolicyRef, SignatureScheme, to_prefixed_hex};
use tempfile::tempdir;

use super::*;
use crate::simulator_funding::distributor_keys;
use crate::wallet::{WalletAccount, wallet_accounts_from};
use crate::worker_settings::WorkerSettings;

/// The key of the account at `position` in the genesis of a devnet of `params`.
fn funded_key(params: &ChainParams, position: u64) -> AccountKeyFile {
    let (scheme, scheme_index) = funded_account(position);
    let seed = funded_seed(params.chain_id, scheme_index, scheme);
    AccountKeyFile::from_seed(scheme, &seed).unwrap()
}

/// What [`SimulatorKeys::load`] makes of a file that holds `key`.
fn load(
    key: &AccountKeyFile,
    network: NetworkChoice,
    params: &ChainParams,
) -> Result<SimulatorKeys, SourceKeyError> {
    let directory = tempdir().unwrap();
    let path = directory.path().join("source-key");
    fs::write(&path, key.to_line().as_bytes()).unwrap();
    SimulatorKeys::load(Some(&path), network, params)
}

/// Every key simulator 1 can derive from `seeds`: 8 workers under the default settings, under
/// `single_key` and under mixed schemes, both recovery keys and the 16 distributors. A guardian
/// is a worker too, which this checks.
fn derived_addresses(seeds: &SeedSource) -> Vec<Address> {
    let params = DEVNET_PARAMS;
    let single = WorkerSettings {
        single_key: true,
        ..WorkerSettings::default()
    };
    let mixed = WorkerSettings {
        single_key: false,
        scheme_probabilities: serde_json::from_str(
            r#"{"SLH-BLAKE2s-128f":50,"SLH-DSA-SHA2-128f":50}"#,
        )
        .unwrap(),
    };
    let default_workers = FundedAccounts::derive(&params, 8, Some((seeds, 1)));
    let workers: Vec<WalletAccount> = [
        wallet_accounts_from(&default_workers, 0),
        single.accounts(&params, seeds, 1, 0..8),
        mixed.accounts(&params, seeds, 1, 0..8),
    ]
    .into_iter()
    .flatten()
    .collect();
    let recovery_keys: Vec<_> = workers
        .iter()
        .filter_map(WalletAccount::recovery_key)
        .map(SigningKey::address)
        .collect();
    assert_eq!(recovery_keys.len(), 2);
    let worker_addresses: Vec<_> = workers.iter().map(WalletAccount::address).collect();
    let guardians: Vec<_> = workers
        .iter()
        .filter_map(|worker| PolicyRef::Stored(worker.policy()).guardian())
        .collect();
    // The odd ones of the default and the mixed workers.
    assert_eq!(guardians.len(), 8);
    assert!(
        guardians
            .iter()
            .all(|guardian| worker_addresses.contains(guardian))
    );
    let distributors = distributor_keys(&params, seeds, 1);
    assert_eq!(distributors.len(), 16);
    [
        worker_addresses,
        recovery_keys,
        distributors.iter().map(|key| key.address()).collect(),
    ]
    .concat()
}

#[test]
fn no_simulator_key_is_public_with_a_secret() {
    let keys = load(
        &funded_key(&DEVNET_PARAMS, 1),
        NetworkChoice::Devnet,
        &DEVNET_PARAMS,
    )
    .unwrap();
    let public = derived_addresses(&SeedSource::Public);
    let secret = derived_addresses(&keys.seeds);
    assert_eq!((public.len(), secret.len()), (42, 42));
    // All of them differ, so no address of one list is in the other.
    let distinct: HashSet<_> = public.into_iter().chain(secret).collect();
    assert_eq!(distinct.len(), 84);
}

#[test]
fn without_a_key_file_the_keys_are_the_public_ones() {
    let keys = SimulatorKeys::load(None, NetworkChoice::Devnet, &DEVNET_PARAMS).unwrap();
    assert_eq!(
        keys.source.address(),
        funded_key(&DEVNET_PARAMS, 1).signing_key().address()
    );
    assert!(matches!(*keys.seeds, SeedSource::Public));
}

#[test]
fn the_testnet_s_simulator_needs_a_key_file() {
    let Err(error) = SimulatorKeys::load(None, NetworkChoice::Testnet, &TESTNET_PARAMS) else {
        panic!("the testnet's simulator started on public keys");
    };
    assert!(
        matches!(error, SourceKeyError::RequiredOnTestnet),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "the testnet's simulator needs the private key of its genesis account: give its file with \
         --source-key-file"
    );
}

/// Checks that `load` refuses `key`, naming its address and `source_address`, and shows no seed.
fn assert_not_the_source(
    key: &AccountKeyFile,
    network: NetworkChoice,
    params: &ChainParams,
    source_address: Address,
) {
    let key_address = key.signing_key().address();
    let Err(error) = load(key, network, params) else {
        panic!("the simulator took the key of {key_address}");
    };
    assert!(
        matches!(error, SourceKeyError::NotTheSource { address, source_address: expected }
            if address == key_address && expected == source_address),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        format!(
            "the source key file holds the key of {key_address}, but this network's genesis funds \
             the simulator at {source_address}"
        )
    );
    let seed_hex = to_prefixed_hex(key.seed());
    assert!(!format!("{error:?}").contains(&seed_hex[2..]));
}

#[test]
fn a_source_key_of_another_account_is_refused() {
    // A devnet whose genesis is not the default one's.
    let params = ChainParams {
        chain_id: ChainId::from_static("DEV_46"),
        ..DEVNET_PARAMS
    };
    let network = NetworkChoice::Devnet;
    let own_key = funded_key(&params, 1);
    let own_address = own_key.signing_key().address();
    assert_eq!(
        network.genesis_accounts(&params)[SIMULATOR_SOURCE].0,
        own_address
    );
    let keys = load(&own_key, network, &params).unwrap();
    assert_eq!(keys.source.address(), own_address);

    let random_key = AccountKeyFile::random(SignatureScheme::SlhBlake2s128f).unwrap();
    for key in [funded_key(&params, 0), random_key] {
        assert_not_the_source(&key, network, &params, own_address);
    }
}

#[test]
fn the_testnet_refuses_the_source_key_anyone_can_derive() {
    let (source_address, _) = TESTNET_GENESIS_ACCOUNTS[SIMULATOR_SOURCE];
    assert_not_the_source(
        &funded_key(&TESTNET_PARAMS, 1),
        NetworkChoice::Testnet,
        &TESTNET_PARAMS,
        source_address,
    );
}

#[test]
fn a_file_without_a_key_is_refused_without_its_text_or_path() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("source-key");
    let refusal = || {
        let Err(error) = SimulatorKeys::load(Some(&path), NetworkChoice::Devnet, &DEVNET_PARAMS)
        else {
            panic!("the simulator started without a source key");
        };
        error
    };
    let missing = refusal();
    assert!(
        matches!(missing, SourceKeyError::KeyFile(KeyFileError::Io(_))),
        "{missing:?}"
    );
    // The path may be a key given in the place of one.
    assert!(!missing.to_string().contains("source-key"));
    fs::write(&path, "SLH-BLAKE2s-128f 0123zz").unwrap();
    let malformed = refusal();
    assert!(
        matches!(malformed, SourceKeyError::KeyFile(_)),
        "{malformed:?}"
    );
    for text in [malformed.to_string(), format!("{malformed:?}")] {
        assert!(!text.contains("0123"), "{text}");
    }
}
