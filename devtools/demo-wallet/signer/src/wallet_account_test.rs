use starknet_pq_devnet_accounts::funded_key;
use starknet_pq_ledger_core::{
    AccountPolicy, ChainId, Delay, PolicyRef, RoleLists, SignatureScheme, SigningKey, Triplet,
};

use super::WalletAccount;
use crate::action::{
    ActionKindRequest, ActionRequest, SignerRole, SigningMode, TransferLine, add_signature,
    tx_body, unsigned_transaction,
};
use crate::hex_bytes::{HexError, to_hex};
use crate::seed_key::SeedKeyError;

const SLH_BLAKE2S: SignatureScheme = SignatureScheme::SlhBlake2s128s;

#[test]
fn test_an_account_is_its_key_alone() {
    let key = || SigningKey::from_seed(SignatureScheme::SlhDsaSha2_128s, &[7; 48]).unwrap();
    let account = WalletAccount::new(key());
    assert_eq!(account.address(), key().address());
    assert_eq!(account.signing_key().public_key(), key().public_key());
    // The key signs alone, at once, with no guardians.
    let active = PolicyRef::Stored(account.policy());
    assert_eq!(active.transfer_triplets(), [Triplet::INITIAL]);
    assert_eq!(active.change_policy_triplets(), [Triplet::INITIAL]);
    assert_eq!(active.guardian(), None);
    assert!(active.watchers().is_empty());
    assert_eq!(active.threshold_as_watcher(), None);
}

#[test]
fn test_a_funded_account_of_even_index_is_the_devnet_s_key_alone() {
    let account = WalletAccount::funded(ChainId::from_static("DEV_7"), 4);
    let key = funded_key(ChainId::from_static("DEV_7"), 4);
    assert_eq!(account.address(), key.address());
    assert_eq!(
        account.policy(),
        &AccountPolicy::single_key(key.public_key().clone())
    );
    assert_eq!(account.guardian(), None);
}

#[test]
fn test_a_funded_account_of_odd_index_has_account_0_as_guardian_and_waits() {
    let guardian = WalletAccount::funded(ChainId::from_static("DEV_7"), 0).address();
    for (index, delay) in [(1, Delay::TenMinutes), (3, Delay::ThirtyMinutes)] {
        let account = WalletAccount::funded(ChainId::from_static("DEV_7"), index);
        let policy = PolicyRef::Stored(account.policy());
        assert_eq!(account.guardian(), Some(guardian));
        assert_eq!(
            policy.transfer_triplets(),
            [Triplet::new(true, 1, delay).unwrap()]
        );
        assert_eq!(
            policy.change_policy_triplets(),
            [Triplet::new(false, 1, delay).unwrap()]
        );
    }
}

#[test]
fn test_signs_a_transfer_of_an_odd_account_with_account_0_as_its_guardian() {
    let request = ActionRequest {
        chain_id: ChainId::from_static("DEV_7"),
        nonce: 1,
        price: "2".to_owned(),
        signing_mode: SigningMode::Both,
        sender: None,
        metadata: None,
        action: ActionKindRequest::Transfers {
            triplet_index: 0,
            transfers: vec![TransferLine {
                recipient: to_hex(&[5; 32]),
                amount: "1".to_owned(),
            }],
            allow_zero_amounts: false,
            allow_self_transfer: false,
        },
    };
    let odd = WalletAccount::funded(ChainId::from_static("DEV_7"), 1);
    let account_0 = WalletAccount::funded(ChainId::from_static("DEV_7"), 0);
    assert_eq!(odd.guardian(), Some(account_0.address()));
    let body = tx_body(odd.address(), &request).unwrap();
    assert_eq!(body.check(), Ok(()));
    let chain_id = ChainId::from_static("DEV_7");
    let owner_signed = add_signature(
        unsigned_transaction(body),
        chain_id,
        SignerRole::Owner,
        odd.signing_key(),
    )
    .unwrap();
    let co_signed = add_signature(
        owner_signed,
        chain_id,
        SignerRole::Guardian,
        account_0.signing_key(),
    )
    .unwrap();
    assert_eq!(
        co_signed
            .authorization
            .verify_signatures(&co_signed.tx_hash(chain_id)),
        Ok(())
    );
    assert_eq!(
        co_signed.authorization.signers(),
        RoleLists::from_single_signers(
            Some(odd.signing_key().public_key().clone()),
            Some(account_0.signing_key().public_key().clone())
        )
    );
    assert!(
        account_0.policy().keys()[0]
            .slots()
            .eq([account_0.signing_key().public_key()])
    );
}

#[test]
fn test_gives_the_address_the_browser_build_gives_for_a_funded_account() {
    // Funded account 450 of SNL1_DEVNET, of SLH-BLAKE2s-128f. The wallet's TypeScript test pins
    // the same address for the WebAssembly build.
    assert_eq!(
        to_hex(
            WalletAccount::funded(ChainId::DEVNET, 450)
                .address()
                .as_bytes()
        ),
        "0xbd938ee924d8838f312377cb7b7e9bac4baf52f8f9ca169a0f2a1bf500e250e3"
    );
}

#[test]
fn test_an_account_made_in_the_wallet_uses_its_key_hash() {
    let account = WalletAccount::from_seed_hex(SLH_BLAKE2S, &to_hex(&[9; 48])).unwrap();
    let key = SigningKey::from_seed(SLH_BLAKE2S, &[9; 48]).unwrap();
    assert_eq!(account.address(), key.address());
    // The wallet's TypeScript test pins the same seed and address for the WebAssembly build.
    assert_eq!(
        to_hex(account.address().as_bytes()),
        "0x507c0a92ac9351f68aaa481d154fd15e62c8a7df7e32ef066e66d850f2ed9eda"
    );
}

#[test]
fn test_refuses_a_seed_that_gives_no_key() {
    assert_eq!(
        WalletAccount::from_seed_hex(SLH_BLAKE2S, &to_hex(&[1; 47])).err(),
        Some(SeedKeyError::Length {
            scheme: "SLH-BLAKE2s-128s",
            expected: 48,
            found: 47
        })
    );
    assert_eq!(
        WalletAccount::from_seed_hex(SLH_BLAKE2S, "09").err(),
        Some(SeedKeyError::Hex(HexError::MissingPrefix))
    );
}
