use crate::{FAKE_NETWORK, FakeAccount};
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Address, GasPrice, Nonce, PolicyRef, SchemeLengthError, SchemeSet,
    SignaturePosition, SignatureScheme, SignerError, SigningKey, TransactionVersion, Transfers,
    TripletIndex, TxBody,
};

#[test]
fn test_account_is_the_key_from_its_seed() {
    for scheme in SignatureScheme::ALL {
        let seed = vec![4; scheme.seed_bytes()];
        let account = FakeAccount::from_seed(scheme, &seed).expect("the scheme's length");
        let key = SigningKey::from_seed(scheme, &seed).expect("the scheme's length");
        assert_eq!(account.scheme(), scheme);
        assert_eq!(account.address(), key.address());
        assert_eq!(account.signing_key().public_key(), key.public_key());
    }
}

#[test]
fn test_account_starts_with_the_original_key() {
    for scheme in SignatureScheme::ALL {
        let seed = vec![4; scheme.seed_bytes()];
        let account = FakeAccount::from_seed(scheme, &seed).expect("the scheme's length");
        let key = account.signing_key().public_key().clone();
        assert_eq!(account.policy(), &AccountPolicy::single_key(key));
    }
    let first =
        FakeAccount::from_seed(SignatureScheme::SlhBlake2s128s, &[4; 48]).expect("48 bytes");
    let other =
        FakeAccount::from_seed(SignatureScheme::SlhBlake2s128s, &[5; 48]).expect("48 bytes");
    assert_ne!(first.policy(), other.policy());
}

#[test]
fn test_seed_of_the_wrong_length_is_rejected() {
    assert_eq!(
        FakeAccount::from_seed(SignatureScheme::SlhDsaSha2_128s, &[4; 32]).map(|_| ()),
        Err(SchemeLengthError {
            scheme: SignatureScheme::SlhDsaSha2_128s,
            expected: 48,
            len: 32
        })
    );
}

#[test]
fn test_signed_action_is_authorized_for_its_sender() {
    let account = account();
    for nonce in [0, 1] {
        let body = tx_body(account.address(), nonce);
        let transaction = account.sign_action(body.clone());
        assert_eq!(transaction.body, body);
        assert_eq!(
            transaction.authorization.sender()[0].public_key(),
            account.signing_key().public_key()
        );
        assert!(transaction.authorization.guardian().is_empty());
        assert_eq!(
            transaction.authorization.verify_signatures(
                &transaction.tx_hash(FAKE_NETWORK),
                SchemeSet::single(account.scheme())
            ),
            Ok(())
        );
    }
}

#[test]
fn test_signature_valid_for_another_sender_is_unauthorized() {
    let owner = account();
    let other = another();
    let enabled = SchemeSet::single(owner.scheme());
    for nonce in [0, 1] {
        let tx = owner.sign_action(tx_body(other.address(), nonce));
        assert_eq!(
            tx.authorization
                .verify_signatures(&tx.tx_hash(FAKE_NETWORK), enabled),
            Ok(())
        );
        assert_eq!(
            tx.authorization.signers().authorize(
                tx.body.action.policy_action(),
                (other.address(), PolicyRef::Stored(other.policy())),
                || None,
                enabled,
                &[]
            ),
            Err(SignerError::UnauthorizedKey(SignaturePosition::Sender(0)))
        );
    }
}

#[test]
fn test_co_signatures_and_recovery_keep_the_roles_separate() {
    let owner = account();
    let guardian = another();
    let body = tx_body(owner.address(), 0);
    let both = owner.co_sign_action(body.clone(), &guardian);
    assert_eq!(both.body, body);
    assert_eq!(
        both.authorization.sender()[0].public_key(),
        owner.signing_key().public_key()
    );
    let change = TxBody {
        action: Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).unwrap(),
            proposed_policy: owner.policy().clone(),
        },
        ..body
    };
    let recovery = guardian.sign_as_guardian(change.clone());
    assert_eq!(recovery.body, change);
    assert!(recovery.authorization.sender().is_empty());
    for tx in [both, recovery] {
        assert_eq!(
            tx.authorization.guardian()[0].public_key(),
            guardian.signing_key().public_key()
        );
        assert_eq!(
            tx.authorization
                .verify_signatures(&tx.tx_hash(FAKE_NETWORK), SchemeSet::single(owner.scheme())),
            Ok(())
        );
    }
}

fn another() -> FakeAccount {
    FakeAccount::from_seed(SignatureScheme::SlhBlake2s128s, &[5; 48]).unwrap()
}

#[test]
fn test_debug_shows_only_the_address() {
    let account = account();
    assert_eq!(
        format!("{account:?}"),
        format!(
            "FakeAccount(SLH-BLAKE2s-128s, address={})",
            account.address()
        )
    );
}

fn account() -> FakeAccount {
    FakeAccount::from_seed(SignatureScheme::SlhBlake2s128s, &[4; 48]).expect("48 bytes")
}

fn tx_body(sender: Address, nonce: u64) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender,
        nonce: Nonce(nonce),
        price: GasPrice(1),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            transfers: Transfers::new(Vec::new()).expect("empty"),
        },
        metadata: None,
    }
}
