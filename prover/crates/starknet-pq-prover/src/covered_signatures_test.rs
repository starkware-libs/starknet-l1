use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_circuit_proofs::TxSignature;
use starknet_pq_ledger_core::{BoundedVec, PublicKey, RoleLists};
use starknet_pq_p2p::transaction::{SignatureScheme, Transaction};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeAccount, FakeTxGenerator};

use crate::covered_signatures::covered_signatures;

/// What a format that proves every scheme but SLH-BLAKE2s-128f says.
fn proves_all_but_blake2s_fast(scheme: SignatureScheme) -> bool {
    scheme != SignatureScheme::SlhBlake2s128f
}

fn account(scheme: SignatureScheme, seed_byte: u8) -> FakeAccount {
    FakeAccount::from_seed(scheme, &vec![seed_byte; scheme.seed_bytes()]).unwrap()
}

fn public_key(account: &FakeAccount) -> &PublicKey {
    account.signing_key().public_key()
}

/// The entry of `signer`'s signature on `transaction`, from the account's own key and under
/// its scheme.
fn entry(transaction: &Transaction, signer: &FakeAccount) -> TaggedAuthorizationEntry {
    TaggedAuthorizationEntry {
        entry: AuthorizationEntry {
            tx_hash: transaction.tx_hash(FAKE_NETWORK),
            key_hash: signer.signing_key().public_key().key_hash(),
        },
        scheme: signer.scheme(),
    }
}

#[test]
fn test_only_transactions_signed_wholly_under_the_proven_schemes_are_covered() {
    let mut generator = FakeTxGenerator::new(1);
    let blake2s = account(SignatureScheme::SlhBlake2s128s, 1);
    let blake2s_guardian = account(SignatureScheme::SlhBlake2s128s, 2);
    let sha2 = account(SignatureScheme::SlhDsaSha2_128s, 3);
    let blake2s_fast = account(SignatureScheme::SlhBlake2s128f, 4);

    let owner_alone = blake2s.sign_action(generator.tx_body(&blake2s));
    let sha2_alone = sha2.sign_action(generator.tx_body(&sha2));
    // A proven suite at another parameter set is another scheme, which this format does not
    // cover.
    let other_parameter_set = blake2s_fast.sign_action(generator.tx_body(&blake2s_fast));
    // An owner of a proven scheme with a guardian of the other proven scheme: both signatures
    // are covered, each in its scheme's subtree.
    let mixed_proven_signers = blake2s.co_sign_action(generator.tx_body(&blake2s), &sha2);
    // An owner of a proven scheme with a guardian of an unproven one: one signature the proof
    // cannot cover leaves the whole transaction uncovered.
    let mixed_with_unproven = blake2s.co_sign_action(generator.tx_body(&blake2s), &blake2s_fast);
    let co_signed = blake2s.co_sign_action(generator.tx_body(&blake2s), &blake2s_guardian);
    let transactions = [
        owner_alone.clone(),
        sha2_alone.clone(),
        other_parameter_set,
        mixed_proven_signers.clone(),
        mixed_with_unproven,
        co_signed.clone(),
    ];

    // The covered transactions' signatures in block order, and within one the owner's, then
    // the custodian's, each under its own scheme.
    assert_eq!(
        covered_signatures(FAKE_NETWORK, &transactions, proves_all_but_blake2s_fast)
            .iter()
            .map(TxSignature::entry)
            .collect::<Vec<_>>(),
        [
            entry(&owner_alone, &blake2s),
            entry(&sha2_alone, &sha2),
            entry(&mixed_proven_signers, &blake2s),
            entry(&mixed_proven_signers, &sha2),
            entry(&co_signed, &blake2s),
            entry(&co_signed, &blake2s_guardian),
        ]
    );
}

#[test]
fn test_every_signature_of_a_transaction_several_keys_sign_in_each_role_is_covered() {
    let mut generator = FakeTxGenerator::new(3);
    let sender = account(SignatureScheme::SlhBlake2s128s, 1);
    let mut owners = [
        account(SignatureScheme::SlhBlake2s128s, 6),
        account(SignatureScheme::SlhBlake2s128s, 7),
        account(SignatureScheme::SlhBlake2s128s, 8),
    ];
    let mut guardians = [
        account(SignatureScheme::SlhBlake2s128s, 9),
        account(SignatureScheme::SlhBlake2s128s, 10),
    ];
    // A role's list is in the order of its public keys.
    owners.sort_by(|left, right| public_key(left).cmp(public_key(right)));
    guardians.sort_by(|left, right| public_key(left).cmp(public_key(right)));
    let body = generator.tx_body(&sender);
    let tx_hash = body.tx_hash(FAKE_NETWORK);
    let authorizations = |signers: &[FakeAccount]| {
        signers
            .iter()
            .map(|signer| signer.signing_key().authorize_tx(&tx_hash))
            .collect()
    };
    let transaction = Transaction {
        body,
        authorization: RoleLists::new(
            BoundedVec::new(authorizations(&owners)).unwrap(),
            BoundedVec::new(authorizations(&guardians)).unwrap(),
        )
        .unwrap(),
    };
    // One signature per key: the owners' in list order, then the guardians'.
    assert_eq!(
        covered_signatures(
            FAKE_NETWORK,
            std::slice::from_ref(&transaction),
            proves_all_but_blake2s_fast
        )
        .iter()
        .map(TxSignature::entry)
        .collect::<Vec<_>>(),
        owners
            .iter()
            .chain(&guardians)
            .map(|signer| entry(&transaction, signer))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_a_block_of_no_proven_signature_has_none_covered() {
    let mut generator = FakeTxGenerator::new(2);
    let blake2s_fast = account(SignatureScheme::SlhBlake2s128f, 5);
    let transaction = blake2s_fast.sign_action(generator.tx_body(&blake2s_fast));
    assert_eq!(
        covered_signatures(FAKE_NETWORK, &[transaction], proves_all_but_blake2s_fast),
        vec![]
    );
    assert_eq!(
        covered_signatures(FAKE_NETWORK, &[], proves_all_but_blake2s_fast),
        vec![]
    );
}
