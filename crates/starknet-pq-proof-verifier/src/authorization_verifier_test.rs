//! The verifier of each format: it refuses an empty list, a list with an entry of a scheme it
//! proves no leaf of, and bytes that are not a proof in its layout; and a config whose leaves
//! break their invariant makes none.

use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_ledger_core::{Digest, KeyHash, SignatureScheme, TxHash};

use crate::authorization_verifier::{
    AuthorizationVerifier, CircuitKeys, MAX_AUTHORIZATION_PROOF_BYTES, VerifyError,
};
use crate::proof_config::{AuthorizationProofConfig, InvalidLeavesError, LeafConfig};
use crate::proof_format::ProofFormat;

#[test]
fn test_empty_list_has_no_proof_and_short_bytes_are_malformed() {
    for format in ProofFormat::ALL {
        let verifier = AuthorizationVerifier::of_format(format);
        assert_eq!(verifier.verify(&[0; 64], &[]), Err(VerifyError::Empty));
        // Short, and one byte over the cap. Neither is a proof; that the cap is checked before
        // any parsing is the code's to show, not this test's: zeros would not parse either.
        assert_eq!(MAX_AUTHORIZATION_PROOF_BYTES, 2_097_152);
        for len in [0, 1, 64, MAX_AUTHORIZATION_PROOF_BYTES + 1] {
            assert_eq!(
                verifier.verify(&vec![0; len], &[entry(1)]),
                Err(VerifyError::Malformed),
                "{format:?}, {len}-byte proof"
            );
        }
    }
}

/// An entry of SLH-BLAKE2s-128s, the scheme every format proves.
fn entry(byte: u8) -> TaggedAuthorizationEntry {
    TaggedAuthorizationEntry {
        entry: AuthorizationEntry {
            tx_hash: TxHash(Digest([byte; 32])),
            key_hash: KeyHash(Digest([byte; 32])),
        },
        scheme: SignatureScheme::SlhBlake2s128s,
    }
}

#[test]
fn test_a_config_whose_leaves_break_their_invariant_makes_no_verifier() {
    let keys = ProofFormat::Standard.circuit_keys();
    let standard = AuthorizationProofConfig::standard();
    let [sha2_leaf, blake_leaf, blake_fast_leaf, sha2_fast_leaf] = standard.leaves.as_slice()
    else {
        panic!("four leaves");
    };
    let with_leaves = |leaves: Vec<LeafConfig>| AuthorizationProofConfig {
        leaves,
        ..standard.clone()
    };
    let cases = [
        ("no leaf", with_leaves(vec![]), InvalidLeavesError::NoLeaf),
        (
            "a leaf of no signature",
            with_leaves(vec![
                sha2_leaf.clone(),
                LeafConfig {
                    signatures: 0,
                    ..blake_leaf.clone()
                },
            ]),
            InvalidLeavesError::NoSignatures {
                scheme: SignatureScheme::SlhBlake2s128s,
            },
        ),
        (
            "leaves out of tag order",
            with_leaves(vec![blake_leaf.clone(), sha2_leaf.clone()]),
            InvalidLeavesError::NotInTagOrder,
        ),
        (
            "two leaves of one scheme",
            with_leaves(vec![blake_leaf.clone(), blake_leaf.clone()]),
            InvalidLeavesError::NotInTagOrder,
        ),
        (
            "fewer leaves than keys",
            with_leaves(vec![sha2_leaf.clone()]),
            InvalidLeavesError::KeysNotOfTheLeaves,
        ),
        (
            "leaves of other schemes than the keys",
            with_leaves(vec![
                sha2_leaf.clone(),
                blake_leaf.clone(),
                sha2_fast_leaf.clone(),
            ]),
            InvalidLeavesError::KeysNotOfTheLeaves,
        ),
    ];
    for (name, config, expected) in cases {
        assert_eq!(
            AuthorizationVerifier::new(&config, &keys).err(),
            Some(expected),
            "{name}"
        );
    }
    // One signature a leaf is the least that makes one.
    let one_signature = with_leaves(
        [sha2_leaf, blake_leaf, blake_fast_leaf, sha2_fast_leaf]
            .map(|leaf| LeafConfig {
                signatures: 1,
                ..leaf.clone()
            })
            .to_vec(),
    );
    let verifier = AuthorizationVerifier::new(&one_signature, &keys).expect("one a leaf");
    assert_eq!(verifier.verify(&[0; 64], &[]), Err(VerifyError::Empty));
    // One leaf, with the keys of it alone, makes one; with the other leaf's keys, none.
    let &[sha2_leaf_keys, blake_leaf_keys, _, _] = keys.leaves.as_slice() else {
        panic!("four leaves");
    };
    let blake_keys = CircuitKeys {
        leaves: vec![blake_leaf_keys],
        ..keys.clone()
    };
    let blake_alone = with_leaves(vec![blake_leaf.clone()]);
    let blake_only =
        AuthorizationVerifier::new(&blake_alone, &blake_keys).expect("the one leaf of its keys");
    let sha2_entry = TaggedAuthorizationEntry {
        scheme: SignatureScheme::SlhDsaSha2_128s,
        ..entry(1)
    };
    assert_eq!(
        blake_only.verify(&[0; 64], &[sha2_entry]),
        Err(VerifyError::UnprovenScheme(
            SignatureScheme::SlhDsaSha2_128s
        ))
    );
    let sha2_keys = CircuitKeys {
        leaves: vec![sha2_leaf_keys],
        ..keys
    };
    assert_eq!(
        AuthorizationVerifier::new(&blake_alone, &sha2_keys).err(),
        Some(InvalidLeavesError::KeysNotOfTheLeaves)
    );
}

#[test]
fn test_an_entry_of_a_scheme_with_no_leaf_has_no_proof() {
    // Every format proves every scheme, so a tree of the standard format's SLH-BLAKE2s-128s leaf
    // alone, with that leaf's keys, stands for a format that proves fewer.
    let format = ProofFormat::Standard;
    let (config, keys) = (format.config(), format.circuit_keys());
    let blake_alone = AuthorizationProofConfig {
        leaves: config
            .leaves
            .into_iter()
            .filter(|leaf| leaf.scheme == SignatureScheme::SlhBlake2s128s)
            .collect(),
        ..config
    };
    let blake_keys = CircuitKeys {
        leaves: keys
            .leaves
            .into_iter()
            .filter(|leaf| leaf.scheme == SignatureScheme::SlhBlake2s128s)
            .collect(),
        ..keys
    };
    let verifier = AuthorizationVerifier::new(&blake_alone, &blake_keys).expect("one leaf");
    for unproven_scheme in [
        SignatureScheme::SlhDsaSha2_128s,
        SignatureScheme::SlhBlake2s128f,
        SignatureScheme::SlhDsaSha2_128f,
    ] {
        assert!(!verifier.proves_scheme(unproven_scheme));
        let unproven_entry = TaggedAuthorizationEntry {
            scheme: unproven_scheme,
            ..entry(2)
        };
        // Before any parsing: the bytes are no proof either.
        assert_eq!(
            verifier.verify(&[0; 64], &[entry(1), unproven_entry]),
            Err(VerifyError::UnprovenScheme(unproven_scheme)),
            "{unproven_scheme:?}"
        );
        assert_eq!(verifier.list_output(&[entry(1), unproven_entry]), None);
    }
}
