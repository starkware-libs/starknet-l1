//! The leaf circuit: it holds exactly when every entry's key has the entry's key hash and signed
//! its transaction hash, its output is the list's digest, and its shape depends only on the count.

use circuit_common::finalize::{ComponentSizes, pad_to_targets, raw_component_sizes};
use circuit_common::preprocessed::PreprocessedCircuit;
use circuits::context::FinalizedContext;
use circuits::ivalue::IValue;
use starknet_pq_ledger_core::{SignatureScheme, Transaction};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeAccount, FakeTxGenerator};
use stwo::core::fields::qm31::QM31;

use crate::authorization_circuit::{AuthorizationWitness, leaf_shape, leaf_with_witness};
use crate::tx_signature::TxSignature;
use starknet_pq_authorization_proof::{AuthorizationEntry, authorization_list_hash};

/// Address of the first reserved wire; the circuit's eight output words sit there in order.
const FIRST_OUTPUT_WIRE: usize = 3;

#[test]
fn test_circuit_holds_for_signed_transactions_and_outputs_the_list_hash() {
    let witnesses = signed_witnesses(2);
    let circuit = holds(&witnesses);
    assert!(circuit.is_circuit_valid());
    let values = circuit.values();
    let entries: Vec<AuthorizationEntry> = witnesses
        .iter()
        .map(|witness| AuthorizationEntry {
            tx_hash: witness.tx_hash.into(),
            key_hash: witness.key_hash.into(),
        })
        .collect();
    for (index, word) in authorization_list_hash(&entries)
        .0
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
    {
        let word = u32::from_le_bytes(*word);
        assert_eq!(
            values[FIRST_OUTPUT_WIRE + index],
            *QM31::pack_u32(word).raw(),
            "word {index}"
        );
    }
}

#[test]
fn test_a_changed_signature_fails_the_circuit() {
    let witnesses = signed_witnesses(2);
    // The randomizer, a FORS node, a WOTS+ value and the last authentication path node, in the
    // second transaction's signature.
    for word_index in [0, 100, 1_000, 1_963] {
        let mut changed = witnesses.clone();
        changed[1].signature_words[word_index] ^= 1;
        assert!(
            !holds(&changed).is_circuit_valid(),
            "word {word_index} changed"
        );
    }
}

#[test]
fn test_another_key_under_an_entry_fails_the_circuit() {
    // Each entry carries the other's key and signature: neither key has the entry's key hash.
    let witnesses = signed_witnesses(2);
    let mut swapped = witnesses.clone();
    swapped[0].public_key = witnesses[1].public_key;
    swapped[0].signature_words = witnesses[1].signature_words;
    swapped[1].public_key = witnesses[0].public_key;
    swapped[1].signature_words = witnesses[0].signature_words;
    assert!(!holds(&swapped).is_circuit_valid());
}

#[test]
fn test_any_key_s_signature_holds_under_its_own_hash_and_under_no_other() {
    // Another account signs the body of the first. The proof says which key signed, not whose
    // transaction it is: under the signer's key hash the circuit holds, and under the hash of
    // the sender's key, which did not sign, it does not.
    let mut generator = FakeTxGenerator::with_scheme(9, SignatureScheme::SlhBlake2s128s);
    let sender = generator.account();
    let signer = generator.account();
    let transaction = signer
        .sign_action(generator.tx_body(&sender))
        .expect("signs");
    let witness = AuthorizationWitness::of(&signature_of(&transaction));
    assert_eq!(
        witness.key_hash,
        signer.signing_key().public_key().key_hash().0.0
    );
    assert!(holds(std::slice::from_ref(&witness)).is_circuit_valid());
    let mut under_the_sender = witness;
    under_the_sender.key_hash = sender.signing_key().public_key().key_hash().0.0;
    assert!(!holds(&[under_the_sender]).is_circuit_valid());
}

#[test]
fn test_a_signature_on_another_transaction_fails_the_circuit() {
    // The entry names the first transaction's hash, but the signature is the second's, by the
    // same account.
    let mut generator = FakeTxGenerator::with_scheme(9, SignatureScheme::SlhBlake2s128s);
    let account = generator.account();
    let first = sign(&account, &mut generator);
    let second = sign(&account, &mut generator);
    let mut witness = AuthorizationWitness::of(&signature_of(&first));
    witness.signature_words = AuthorizationWitness::of(&signature_of(&second)).signature_words;
    assert!(!holds(&[witness]).is_circuit_valid());
}

#[test]
fn test_shape_depends_only_on_the_count() {
    // Targets that hold three signatures, far below the standard leaf's 2^25 rows.
    let target_sizes = &ComponentSizes {
        eq: 1 << 15,
        qm31_ops: 1 << 18,
        m31_to_u32: 1 << 14,
        triple_xor: 1 << 17,
        blake_g_gate: 1 << 20,
    };
    let three = signed_witnesses(3);
    let shape = pad_and_preprocess(leaf_shape(3), target_sizes);
    assert_eq!(
        pad_and_preprocess(leaf_with_witness(&three), target_sizes),
        shape
    );
    // Other transactions of the same count give the same circuit.
    let mut other = three.clone();
    other.swap(0, 2);
    other[1] = three[0].clone();
    assert_eq!(
        pad_and_preprocess(leaf_with_witness(&other), target_sizes),
        shape
    );
}

/// `context` padded to `target_sizes` and preprocessed: the circuit a prover is made of.
fn pad_and_preprocess(
    mut context: FinalizedContext<impl IValue>,
    target_sizes: &ComponentSizes,
) -> PreprocessedCircuit {
    pad_to_targets(&mut context, target_sizes);
    PreprocessedCircuit::preprocess_circuit(&mut context)
}

#[test]
fn test_each_signature_adds_the_same_rows() {
    // What the standard config's leaf is sized from: 338,400 BLAKE2s G-gate rows per
    // signature, plus 80 for the list hash.
    assert_eq!(
        raw_component_sizes(&leaf_shape(1)),
        ComponentSizes {
            eq: 5_869,
            qm31_ops: 71_335,
            m31_to_u32: 4_192,
            triple_xor: 33_848,
            blake_g_gate: 338_480,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(3)),
        ComponentSizes {
            eq: 17_607,
            qm31_ops: 212_985,
            m31_to_u32: 12_576,
            triple_xor: 101_528,
            blake_g_gate: 1_015_280,
        }
    );
    // The standard leaf: 99 signatures, the most its targets hold (`blake_g_gate` is the first
    // to fill).
    assert_eq!(
        raw_component_sizes(&leaf_shape(99)),
        ComponentSizes {
            eq: 581_031,
            qm31_ops: 7_012_377,
            m31_to_u32: 415_008,
            triple_xor: 3_350_168,
            blake_g_gate: 33_501_680,
        }
    );
}

/// The leaf circuit for `witnesses`, with values.
fn holds(witnesses: &[AuthorizationWitness]) -> FinalizedContext<QM31> {
    leaf_with_witness(witnesses)
}

/// The witnesses of `count` transactions, each from a fresh account and signed by it.
fn signed_witnesses(count: usize) -> Vec<AuthorizationWitness> {
    let mut generator = FakeTxGenerator::with_scheme(5, SignatureScheme::SlhBlake2s128s);
    (0..count)
        .map(|_| {
            let fake = generator.action_transaction().expect("signs");
            AuthorizationWitness::of(&signature_of(&fake.transaction))
        })
        .collect()
}

/// A random action of `account`, signed by it.
fn sign(account: &FakeAccount, generator: &mut FakeTxGenerator) -> Transaction {
    let body = generator.tx_body(account);
    account.sign_action(body).expect("signs")
}

/// The one signature of `transaction`, which its owner signs alone.
fn signature_of(transaction: &Transaction) -> TxSignature {
    TxSignature::of_transaction(FAKE_NETWORK, transaction).expect("the owner signs alone")
}
