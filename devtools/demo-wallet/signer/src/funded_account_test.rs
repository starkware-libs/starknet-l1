use starknet_pq_ledger_core::{ChainId, Delay, PolicyRef, SignatureScheme};

use crate::wallet_account::WalletAccount;
use starknet_pq_devnet_accounts::funded_seed;

const SLH_SHA2: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const SLH_SHA2_128F: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;
const SLH_BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;
const SLH_BLAKE2S_128F: SignatureScheme = SignatureScheme::SlhBlake2s128f;

/// Shared with the devnet's genesis tests, so that the wallet derives the accounts it funds.
const PINNED_FUNDED_ADDRESSES: &[(ChainId, u64, SignatureScheme, &str)] =
    include!("../../../../crates/starknet-pq-devnet/src/funded_addresses.in");

#[test]
fn test_gives_the_devnet_s_pinned_addresses() {
    for &(chain_id, index, scheme, address_hex) in PINNED_FUNDED_ADDRESSES {
        let account = WalletAccount::funded(chain_id, index);
        assert_eq!(
            account.signing_key().scheme(),
            scheme,
            "network {chain_id}, account {index}"
        );
        // `Display`: 64 lowercase hex digits, no `0x`.
        assert_eq!(
            account.address().to_string(),
            address_hex,
            "network {chain_id}, account {index}"
        );
    }
}

#[test]
fn test_funded_accounts_use_the_devnet_rows() {
    for (index, delay) in [
        (1, Delay::TenMinutes),
        (3, Delay::ThirtyMinutes),
        (5, Delay::TenMinutes),
    ] {
        let account = WalletAccount::funded(ChainId::DEVNET, index);
        let policy = PolicyRef::Stored(account.policy());
        assert_eq!(policy.transfer_triplets()[0].delay(), delay);
        assert_eq!(policy.change_policy_triplets()[0].delay(), delay);
        assert_eq!(
            policy.change_policy_triplets().len(),
            if index == 5 { 2 } else { 1 }
        );
    }
}

#[test]
fn test_has_the_scheme_s_seed_length() {
    for scheme in SignatureScheme::ALL {
        assert_eq!(
            funded_seed(ChainId::DEVNET, 448, scheme).len(),
            scheme.seed_bytes()
        );
    }
}
