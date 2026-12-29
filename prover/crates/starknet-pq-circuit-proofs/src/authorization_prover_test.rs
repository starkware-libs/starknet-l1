//! The prover refuses every list it cannot prove, naming the signature at fault, before it
//! builds a circuit, and keeps no column buffer between proofs.

use std::panic::{AssertUnwindSafe, catch_unwind};

use starknet_pq_ledger_core::{Authorization, Signature, SignatureScheme};
use starknet_pq_proof_verifier::{LeafConfig, ProofFormat};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeTxGenerator};
use stwo::core::circle::M31_CIRCLE_LOG_ORDER;

use crate::authorization_prover::{AuthorizationProver, ProveError, check_signatures};
use crate::tx_signature::TxSignature;

/// The leaves of the insecure test format: one of each scheme.
fn leaves() -> Vec<LeafConfig> {
    ProofFormat::InsecureTest.config().leaves
}

/// The leaves of every scheme but `scheme`: a config that does not prove it.
fn leaves_without(scheme: SignatureScheme) -> Vec<LeafConfig> {
    leaves()
        .into_iter()
        .filter(|leaf| leaf.scheme != scheme)
        .collect()
}

#[test]
fn test_empty_list_is_refused() {
    assert_eq!(check_signatures(&leaves(), &[]), Err(ProveError::Empty));
}

#[test]
fn test_valid_signatures_of_every_proven_scheme_pass() {
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 2);
    for scheme in [
        SignatureScheme::SlhDsaSha2_128s,
        SignatureScheme::SlhBlake2s128f,
        SignatureScheme::SlhDsaSha2_128f,
    ] {
        signatures.extend(signed(scheme, 1));
    }
    assert_eq!(check_signatures(&leaves(), &signatures), Ok(()));
}

#[test]
fn test_a_signature_of_a_scheme_the_config_does_not_prove_is_refused() {
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 1);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128s, 1));
    assert_eq!(
        check_signatures(
            &leaves_without(SignatureScheme::SlhDsaSha2_128s),
            &signatures
        ),
        Err(ProveError::UnsupportedScheme {
            signature_index: 1,
            scheme: SignatureScheme::SlhDsaSha2_128s,
        })
    );
    let mut signatures = signed(SignatureScheme::SlhDsaSha2_128s, 1);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128f, 1));
    assert_eq!(
        check_signatures(
            &leaves_without(SignatureScheme::SlhDsaSha2_128f),
            &signatures
        ),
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

#[test]
#[ignore = "Generating proofs takes minutes on a CI runner."]
fn test_each_proof_leaves_no_column_buffer_in_the_shared_pool() {
    // Two signatures of each scheme, each a leaf under this format, so the pushes prove every
    // circuit of the tree (each leaf, each leaf fold) and a leaf after a fold, and `finish` the
    // fold. The pool is checked after each push, not only at the end.
    let prover = AuthorizationProver::new(&ProofFormat::InsecureTest.config()).expect("it fits");
    let mut signatures = signed(SignatureScheme::SlhBlake2s128s, 2);
    signatures.extend(signed(SignatureScheme::SlhDsaSha2_128s, 2));
    let mut proof = prover.start();
    for (index, signature) in signatures.iter().enumerate() {
        proof.push(signature).expect("the signature is authorized");
        assert_no_column_buffer(&prover, &format!("after signature {index}"));
    }
    proof.finish().expect("a signature was pushed");
    assert_no_column_buffer(&prover, "after the root");
}

/// Asserts that the pool the tree's circuits share holds no buffer, naming `when` if it does.
fn assert_no_column_buffer(prover: &AuthorizationProver, when: &str) {
    // The pool has no count: `take` panics when it holds no buffer of the size.
    let pool = &prover.provers.fold.caches().base_column_pool;
    for log_size in 0..=M31_CIRCLE_LOG_ORDER {
        assert!(
            catch_unwind(AssertUnwindSafe(|| pool.take(log_size))).is_err(),
            "{when}, the pool holds a buffer of 2^{log_size} elements"
        );
    }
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
