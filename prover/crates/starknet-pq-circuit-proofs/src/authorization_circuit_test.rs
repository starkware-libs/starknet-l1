//! The leaf circuits: each holds exactly when every entry's key has the entry's key hash and
//! signed its transaction hash, its output is the list's digest, and its shape depends only on
//! its scheme and the count.

use circuit_common::finalize::{ComponentSizes, pad_to_targets, raw_component_sizes};
use circuit_common::preprocessed::PreprocessedCircuit;
use circuits::context::FinalizedContext;
use circuits::ivalue::IValue;
use starknet_pq_ledger_core::{PublicKey, SignatureScheme, Transaction};
use starknet_pq_test_utils::{FAKE_NETWORK, FakeAccount, FakeTxGenerator};
use stwo::core::fields::qm31::QM31;

use crate::authorization_circuit::{AuthorizationWitness, LeafScheme, build_leaf, leaf_shape};
use crate::tx_signature::TxSignature;
use starknet_pq_authorization_proof::{AuthorizationEntry, authorization_list_hash};

/// Address of the first reserved wire; the circuit's eight output words sit there in order.
const FIRST_OUTPUT_WIRE: usize = 3;

/// Every leaf scheme, in tag order.
const SCHEMES: [LeafScheme; 4] = [
    LeafScheme::SlhDsaSha2_128s,
    LeafScheme::SlhBlake2s128s,
    LeafScheme::SlhBlake2s128f,
    LeafScheme::SlhDsaSha2_128f,
];

#[test]
fn test_each_leaf_holds_for_signed_transactions_and_outputs_the_list_hash() {
    for scheme in SCHEMES {
        let witnesses = signed_witnesses(scheme, 2);
        let circuit = build_leaf::<QM31>(scheme, &witnesses);
        assert!(circuit.is_circuit_valid(), "{scheme:?}");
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
                "{scheme:?} word {index}"
            );
        }
    }
}

#[test]
fn test_a_changed_signature_fails_each_leaf() {
    for scheme in SCHEMES {
        let witnesses = signed_witnesses(scheme, 2);
        // The randomizer, a FORS node, a WOTS+ value and the last authentication path node, in
        // the second transaction's signature.
        let last_word = witnesses[1].signature_words.len() - 1;
        for word_index in [0, 100, 1_000, last_word] {
            let mut changed_witnesses = witnesses.clone();
            let [_, second_witness] = changed_witnesses.as_mut_slice() else {
                panic!("two witnesses");
            };
            second_witness.signature_words[word_index] ^= 1;
            assert!(
                !build_leaf::<QM31>(scheme, &changed_witnesses).is_circuit_valid(),
                "{scheme:?} word {word_index} changed"
            );
        }
    }
}

#[test]
#[should_panic(expected = "a leaf verifies one scheme")]
fn test_a_witness_of_another_scheme_than_the_leaf_s_is_refused() {
    let witnesses = signed_witnesses(LeafScheme::SlhDsaSha2_128s, 1);
    build_leaf::<QM31>(LeafScheme::SlhBlake2s128s, &witnesses);
}

#[test]
fn test_a_key_s_hash_under_another_scheme_s_tag_fails_the_circuit() {
    // The key hash's preimage holds the leaf's scheme tag: the hash a key of the same bytes
    // would have under another scheme, here the next in tag order, does not match. The leaf
    // holds under the key's own hash first, so the failure is the hash's.
    for (scheme, other_scheme) in SCHEMES.into_iter().zip(SCHEMES.into_iter().cycle().skip(1)) {
        let mut witnesses = signed_witnesses(scheme, 1);
        assert!(
            build_leaf::<QM31>(scheme, &witnesses).is_circuit_valid(),
            "{scheme:?}"
        );
        let [witness] = witnesses.as_mut_slice() else {
            panic!("one witness");
        };
        witness.key_hash = PublicKey::new(other_scheme.scheme(), &witness.public_key)
            .expect("every scheme has a 32-byte key")
            .key_hash()
            .0
            .0;
        assert!(
            !build_leaf::<QM31>(scheme, &witnesses).is_circuit_valid(),
            "{scheme:?}"
        );
    }
}

#[test]
fn test_any_key_s_signature_holds_under_its_own_hash_and_under_no_other() {
    // Another account signs the body of the first. The proof says which key signed, not whose
    // transaction it is: under the signer's key hash the circuit holds, and under the hash of
    // the sender's key, which did not sign, it does not.
    let mut generator = FakeTxGenerator::with_scheme(9, SignatureScheme::SlhBlake2s128s);
    let sender = generator.account();
    let signer = generator.account();
    let transaction = signer.sign_action(generator.tx_body(&sender));
    let witness = AuthorizationWitness::of(&signature_of(&transaction));
    assert_eq!(
        witness.key_hash,
        signer.signing_key().public_key().key_hash().0.0
    );
    let scheme = LeafScheme::SlhBlake2s128s;
    assert!(build_leaf::<QM31>(scheme, std::slice::from_ref(&witness)).is_circuit_valid());
    let mut under_the_sender = witness;
    under_the_sender.key_hash = sender.signing_key().public_key().key_hash().0.0;
    assert!(!build_leaf::<QM31>(scheme, &[under_the_sender]).is_circuit_valid());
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
    assert!(!build_leaf::<QM31>(LeafScheme::SlhBlake2s128s, &[witness]).is_circuit_valid());
}

#[test]
fn test_shape_depends_only_on_the_scheme_and_the_count() {
    // Targets that hold three signatures of any scheme, far below the standard leaves' rows.
    let target_sizes = &ComponentSizes {
        eq: 1 << 15,
        qm31_ops: 1 << 21,
        m31_to_u32: 1 << 15,
        triple_xor: 1 << 19,
        blake_g_gate: 1 << 22,
        u32_add: 1 << 19,
        sha256_schedule: 1 << 18,
        sha256_rounds: 1 << 20,
    };
    for scheme in SCHEMES {
        let three = signed_witnesses(scheme, 3);
        let shape = pad_and_preprocess(leaf_shape(scheme, 3), target_sizes);
        assert_eq!(
            pad_and_preprocess(build_leaf::<QM31>(scheme, &three), target_sizes),
            shape,
            "{scheme:?}"
        );
        // Other transactions of the same count give the same circuit.
        let mut other = three.clone();
        other.swap(0, 2);
        other[1] = three[0].clone();
        assert_eq!(
            pad_and_preprocess(build_leaf::<QM31>(scheme, &other), target_sizes),
            shape,
            "{scheme:?}"
        );
    }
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
    let leaf_shape = |num_signatures| leaf_shape(LeafScheme::SlhBlake2s128s, num_signatures);
    assert_eq!(
        raw_component_sizes(&leaf_shape(1)),
        ComponentSizes {
            eq: 1_344,
            qm31_ops: 68_651,
            m31_to_u32: 4_120,
            triple_xor: 33_848,
            blake_g_gate: 338_480,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(3)),
        ComponentSizes {
            eq: 4_032,
            qm31_ops: 205_039,
            m31_to_u32: 12_360,
            triple_xor: 101_528,
            blake_g_gate: 1_015_280,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
    // The standard leaf: 99 signatures, the most its targets hold (`blake_g_gate` is the first
    // to fill).
    assert_eq!(
        raw_component_sizes(&leaf_shape(99)),
        ComponentSizes {
            eq: 133_056,
            qm31_ops: 6_751_862,
            m31_to_u32: 407_880,
            triple_xor: 3_350_168,
            blake_g_gate: 33_501_680,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
}

#[test]
fn test_each_sha2_signature_adds_the_same_rows() {
    // What the standard config's SHA2 leaf is sized from: 3,999 SHA-256 compressions per
    // signature, 16 `sha256_rounds` rows each, so 65 signatures fill a 2^22-row trace, and the
    // key hash and the list hash in BLAKE2s.
    let leaf_shape = |num_signatures| leaf_shape(LeafScheme::SlhDsaSha2_128s, num_signatures);
    assert_eq!(
        raw_component_sizes(&leaf_shape(1)),
        ComponentSizes {
            eq: 1_531,
            qm31_ops: 188_958,
            m31_to_u32: 4_368,
            triple_xor: 24,
            blake_g_gate: 240,
            u32_add: 31_992,
            sha256_schedule: 23_994,
            sha256_rounds: 63_984,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(3)),
        ComponentSizes {
            eq: 4_593,
            qm31_ops: 566_026,
            m31_to_u32: 13_104,
            triple_xor: 56,
            blake_g_gate: 560,
            u32_add: 95_976,
            sha256_schedule: 71_982,
            sha256_rounds: 191_952,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(65)),
        ComponentSizes {
            eq: 99_515,
            qm31_ops: 12_255_147,
            m31_to_u32: 283_920,
            triple_xor: 1_048,
            blake_g_gate: 10_480,
            u32_add: 2_079_480,
            sha256_schedule: 1_559_610,
            sha256_rounds: 4_158_960,
        }
    );
}

#[test]
fn test_each_blake2s_128f_signature_adds_the_same_rows() {
    // What a BLAKE2s-128f leaf is sized from: 987,840 G-gate rows per signature (the
    // verifier's 987,680 and the key hash's 160), plus 80 for the list hash, so 33 signatures
    // take 32,598,800 of a 2^25-row trace, the most it holds; 34 would not fit.
    let leaf_shape = |num_signatures| leaf_shape(LeafScheme::SlhBlake2s128f, num_signatures);
    assert_eq!(
        raw_component_sizes(&leaf_shape(1)),
        ComponentSizes {
            eq: 3_476,
            qm31_ops: 198_116,
            m31_to_u32: 8_736,
            triple_xor: 98_792,
            blake_g_gate: 987_920,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(3)),
        ComponentSizes {
            eq: 10_428,
            qm31_ops: 593_346,
            m31_to_u32: 26_208,
            triple_xor: 296_360,
            blake_g_gate: 2_963_600,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(33)),
        ComponentSizes {
            eq: 114_708,
            qm31_ops: 6_521_849,
            m31_to_u32: 288_288,
            triple_xor: 3_259_880,
            blake_g_gate: 32_598_800,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
}

#[test]
fn test_each_sha2_128f_signature_adds_the_same_rows() {
    // What a SHA2-128f leaf is sized from: 12,083 SHA-256 compressions per signature, 16
    // `sha256_rounds` rows each, so 21 signatures take 4,059,888 of a 2^22-row trace, the most
    // it holds; 22 would not fit.
    let leaf_shape = |num_signatures| leaf_shape(LeafScheme::SlhDsaSha2_128f, num_signatures);
    assert_eq!(
        raw_component_sizes(&leaf_shape(1)),
        ComponentSizes {
            eq: 4_008,
            qm31_ops: 553_260,
            m31_to_u32: 9_536,
            triple_xor: 24,
            blake_g_gate: 240,
            u32_add: 96_664,
            sha256_schedule: 72_498,
            sha256_rounds: 193_328,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(3)),
        ComponentSizes {
            eq: 12_024,
            qm31_ops: 1_658_852,
            m31_to_u32: 28_608,
            triple_xor: 56,
            blake_g_gate: 560,
            u32_add: 289_992,
            sha256_schedule: 217_494,
            sha256_rounds: 579_984,
        }
    );
    assert_eq!(
        raw_component_sizes(&leaf_shape(21)),
        ComponentSizes {
            eq: 84_168,
            qm31_ops: 11_609_184,
            m31_to_u32: 200_256,
            triple_xor: 344,
            blake_g_gate: 3_440,
            u32_add: 2_029_944,
            sha256_schedule: 1_522_458,
            sha256_rounds: 4_059_888,
        }
    );
}

/// The witnesses of `count` transactions of `scheme`, each from a fresh account and signed by it.
fn signed_witnesses(scheme: LeafScheme, count: usize) -> Vec<AuthorizationWitness> {
    let mut generator = FakeTxGenerator::with_scheme(5, scheme.scheme());
    (0..count)
        .map(|_| {
            let fake = generator.action_transaction();
            AuthorizationWitness::of(&signature_of(&fake.transaction))
        })
        .collect()
}

/// A random action of `account`, signed by it.
fn sign(account: &FakeAccount, generator: &mut FakeTxGenerator) -> Transaction {
    let body = generator.tx_body(account);
    account.sign_action(body)
}

/// The one signature of `transaction`, which its owner signs alone.
fn signature_of(transaction: &Transaction) -> TxSignature {
    TxSignature::of_transaction(FAKE_NETWORK, transaction).expect("the owner signs alone")
}
