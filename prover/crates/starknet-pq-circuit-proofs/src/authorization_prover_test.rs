//! The prover refuses every list it cannot prove, naming the signature at fault, before it
//! builds a circuit.

use starknet_pq_ledger_core::{Authorization, Signature, SignatureScheme};
use starknet_pq_proof_verifier::{LeafConfig, ProofFormat};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};

use crate::authorization_prover::{ProveError, check_signatures};
use crate::tx_signature::TxSignature;

/// The leaves of the insecure test format: one of each scheme the formats prove.
fn leaves() -> Vec<LeafConfig> {
    ProofFormat::InsecureTest.config().leaves
}

#[test]
fn test_empty_list_is_refused() {
    assert_eq!(check_signatures(&leaves(), &[]), Err(ProveError::Empty));
}

#[test]
fn test_valid_signatures_of_either_proven_scheme_pass() {
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 2);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128s, 1));
    assert_eq!(check_signatures(&leaves(), &signatures), Ok(()));
}

#[test]
fn test_a_signature_of_a_scheme_the_config_does_not_prove_is_refused() {
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 1);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128s, 1));
    let blake2s_leaf: Vec<LeafConfig> = leaves()
        .into_iter()
        .filter(|leaf| leaf.scheme == SignatureScheme::SlhBlake2s128s)
        .collect();
    assert_eq!(
        check_signatures(&blake2s_leaf, &signatures),
        Err(ProveError::UnsupportedScheme {
            signature_index: 1,
            scheme: SignatureScheme::SlhDsaSha2_128s,
        })
    );
    let mut signatures = signed(SignatureScheme::SlhDsaSha2_128s, 1);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128f, 1));
    assert_eq!(
        check_signatures(&leaves(), &signatures),
        Err(ProveError::UnsupportedScheme {
            signature_index: 1,
            scheme: SignatureScheme::SlhDsaSha2_128f,
        })
    );
}

#[test]
fn test_a_tampered_signature_is_refused() {
    for scheme in leaves().iter().map(|leaf| leaf.scheme) {
        let mut signatures = signed(scheme, 2);
        let authorization = &signatures[1].authorization;
        let mut signature_bytes = authorization.signature().as_bytes().to_vec();
        signature_bytes[100] ^= 1;
        signatures[1].authorization = Authorization::new(
            authorization.public_key().clone(),
            Signature::new(scheme, &signature_bytes).expect("same length"),
        )
        .expect("same scheme");
        assert_eq!(
            check_signatures(&leaves(), &signatures),
            Err(ProveError::InvalidSignature { signature_index: 1 }),
            "{scheme:?}"
        );
    }
}

#[test]
fn test_a_signature_on_another_transaction_is_refused() {
    // The second signature is given the first's transaction hash, which its key did not sign.
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 2);
    signatures[1].tx_hash = signatures[0].tx_hash;
    assert_eq!(
        check_signatures(&leaves(), &signatures),
        Err(ProveError::InvalidSignature { signature_index: 1 })
    );
}

#[test]
fn test_two_keys_may_sign_one_transaction() {
    // One entry per signature: a second key's signature on the same transaction is another
    // entry, as for an account whose definition has two keys.
    let mut generator = FakeTxGenerator::with_scheme(3, SignatureScheme::SlhBlake2s128s);
    let (first, second) = (generator.account(), generator.account());
    let body = generator.tx_body(&first);
    let signatures = [&first, &second].map(|account| {
        TxSignature::of_transaction(FAKE_NETWORK, &account.sign_action(body.clone()))
            .expect("the owner signs alone")
    });
    assert_eq!(check_signatures(&leaves(), &signatures), Ok(()));
    assert_eq!(signatures[0].tx_hash, signatures[1].tx_hash);
    assert_eq!(
        signatures.map(|signature| signature.entry().entry.key_hash),
        [
            first.signing_key().public_key().key_hash(),
            second.signing_key().public_key().key_hash()
        ]
    );
}

/// The signatures of `count` transactions of `scheme`, each from a fresh account and signed by
/// it.
fn signed(scheme: SignatureScheme, count: usize) -> Vec<TxSignature> {
    let mut generator = FakeTxGenerator::with_scheme(3, scheme);
    (0..count)
        .map(|_| {
            TxSignature::of_transaction(FAKE_NETWORK, &generator.action_transaction().transaction)
                .expect("the owner signs alone")
        })
        .collect()
}
