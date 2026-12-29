//! A node's verifier accepts a proof the prover workspace made, with nothing but the keys this
//! crate pins: no circuit is built and no nightly toolchain is used.
//!
//! The proof is committed (`tests/vectors/insecure_test_four_signatures.proof`): the prover
//! workspace made it of four fake signatures, one of each scheme the format proves, under the
//! insecure test format, and a test there checks that it still makes the same bytes
//! (`test_the_committed_proof_vector_is_the_proof_of_its_signatures`). Both workspaces use
//! the same fixed hashes and fake accounts, independent of the current transaction encoding.

use starknet_pq_authorization_proof::ProofVerifier;
use starknet_pq_authorization_proof::{
    AuthorizationEntry, ProofBytes, ProofOutput, TaggedAuthorizationEntry,
};
use starknet_pq_ledger_core::{Digest, KeyHash, SignatureScheme};
use starknet_pq_proof_verifier::{AuthorizationVerifier, FormatVerifier, ProofFormat, VerifyError};
use starknet_pq_test_utils::proof_vector_inputs;

const VECTOR: &[u8] = include_bytes!("vectors/insecure_test_four_signatures.proof");

/// The vector's entries: a key's of each scheme, in the order of `proof_vector_inputs`.
fn vector_entries() -> Vec<TaggedAuthorizationEntry> {
    let entries: Vec<TaggedAuthorizationEntry> = proof_vector_inputs()
        .into_iter()
        .map(|(tx_hash, key)| TaggedAuthorizationEntry {
            entry: AuthorizationEntry {
                tx_hash,
                key_hash: key.public_key().key_hash(),
            },
            scheme: key.public_key().scheme(),
        })
        .collect();
    assert_eq!(
        entries.iter().map(|entry| entry.scheme).collect::<Vec<_>>(),
        [
            SignatureScheme::SlhBlake2s128s,
            SignatureScheme::SlhDsaSha2_128s,
            SignatureScheme::SlhBlake2s128f,
            SignatureScheme::SlhDsaSha2_128f,
        ]
    );
    entries
}

#[test]
fn the_pinned_keys_verify_a_proof_of_the_prover_for_its_entries_only() {
    let verifier = AuthorizationVerifier::of_format(ProofFormat::InsecureTest);
    let entries = vector_entries();
    assert_eq!(VECTOR.len(), 33_032);
    assert_eq!(verifier.verify(VECTOR, &entries), Ok(()));
    // By its output, as a node checks a chain proof.
    let output = verifier.list_output(&entries).expect("four entries");
    assert_eq!(verifier.verify_output(VECTOR, &output), Ok(()));
    // The entries are of different schemes, so their order in the list does not change the
    // tree: each is in its scheme's subtree.
    let mut reversed = entries.clone();
    reversed.reverse();
    assert_eq!(verifier.verify(VECTOR, &reversed), Ok(()));

    // Other entries: one dropped, and a key that did not sign.
    let other_key = [
        entries[0],
        TaggedAuthorizationEntry {
            entry: AuthorizationEntry {
                key_hash: KeyHash(Digest([0x5e; 32])),
                ..entries[1].entry
            },
            ..entries[1]
        },
    ];
    for (name, other) in [
        ("the last entry dropped", &entries[..3]),
        ("the first entry dropped", &entries[1..]),
        ("another key hash", &other_key[..]),
    ] {
        assert_eq!(
            verifier.verify(VECTOR, other),
            Err(VerifyError::Rejected),
            "{name}"
        );
    }
    // An entry under another proven scheme falls in another subtree, whose root no proof of
    // it has.
    let schemes_swapped = [
        TaggedAuthorizationEntry {
            scheme: SignatureScheme::SlhDsaSha2_128s,
            ..entries[0]
        },
        TaggedAuthorizationEntry {
            scheme: SignatureScheme::SlhBlake2s128s,
            ..entries[1]
        },
        entries[2],
        entries[3],
    ];
    assert_eq!(
        verifier.verify(VECTOR, &schemes_swapped),
        Err(VerifyError::Rejected)
    );
}

#[test]
fn changed_truncated_and_extended_bytes_are_refused() {
    let verifier = AuthorizationVerifier::of_format(ProofFormat::InsecureTest);
    let entries = vector_entries();
    // A flipped bit near the start, in the middle and in the last byte.
    for offset in [16, VECTOR.len() / 2, VECTOR.len() - 1] {
        let mut changed = VECTOR.to_vec();
        changed[offset] ^= 1;
        assert!(
            verifier.verify(&changed, &entries).is_err(),
            "a bit flipped at byte {offset}"
        );
    }
    assert_eq!(
        verifier.verify(&VECTOR[..VECTOR.len() - 1], &entries),
        Err(VerifyError::Malformed)
    );
    let mut extended = VECTOR.to_vec();
    extended.push(0);
    assert_eq!(
        verifier.verify(&extended, &entries),
        Err(VerifyError::Malformed)
    );
}

#[test]
fn a_verifier_of_another_format_refuses_the_proof() {
    // The standard format's proofs have another layout, so the bytes are not one of them.
    let verifier = AuthorizationVerifier::of_format(ProofFormat::Standard);
    assert_eq!(
        verifier.verify(VECTOR, &vector_entries()),
        Err(VerifyError::Malformed)
    );
}

#[test]
fn the_verifier_a_node_is_given_answers_as_the_format_s_own() {
    let verifier = FormatVerifier::new(ProofFormat::InsecureTest);
    let direct = AuthorizationVerifier::of_format(ProofFormat::InsecureTest);
    let entries = vector_entries();
    let proof = ProofBytes::new(VECTOR.to_vec()).expect("under the cap");
    assert_eq!(verifier.format(), 255);

    // A range's digest is the output of its proof, and none for no entries.
    let digest = verifier.range_digest(&entries).expect("two entries");
    assert_eq!(
        digest.0,
        direct.list_output(&entries).expect("two entries").0
    );
    assert_eq!(verifier.range_digest(&[]), None);
    assert!(verifier.verifies(&proof, &digest));

    // Folding is the prover's combination, in this order: onto the chain's output.
    let other = verifier.range_digest(&entries[..1]).expect("one entry");
    let folded = verifier.fold_output(&digest, &other);
    assert_eq!(
        Some(folded.0),
        direct
            .chain_output(&[
                direct.list_output(&entries).expect("two entries"),
                direct.list_output(&entries[..1]).expect("one entry"),
            ])
            .map(|output| output.0)
    );
    // The order matters: the other way round it is the other combination.
    assert_eq!(
        Some(verifier.fold_output(&other, &digest).0),
        direct
            .chain_output(&[
                direct.list_output(&entries[..1]).expect("one entry"),
                direct.list_output(&entries).expect("two entries"),
            ])
            .map(|output| output.0)
    );

    // Another output, and bytes that are no proof.
    assert!(!verifier.verifies(&proof, &other));
    assert!(!verifier.verifies(&proof, &ProofOutput([0; 32])));
    let not_a_proof = ProofBytes::new(vec![7; 64]).expect("under the cap");
    assert!(!verifier.verifies(&not_a_proof, &digest));
}
