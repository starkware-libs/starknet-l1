use starknet_pq_authorization_proof::{ProofVerifier, STANDARD_PROOF_FORMAT};
use starknet_pq_ledger_core::SignatureScheme;

use crate::format_verifier::FormatVerifier;
use crate::proof_config::AuthorizationProofConfig;

use crate::proof_format::{INSECURE_TEST_PROOF_FORMAT, ProofFormat, digest_of_hex};

#[test]
fn test_each_format_has_its_tag() {
    assert_eq!(ProofFormat::Standard.tag(), STANDARD_PROOF_FORMAT);
    assert_eq!(ProofFormat::InsecureTest.tag(), INSECURE_TEST_PROOF_FORMAT);
}

#[test]
fn test_the_standard_format_is_the_standard_config() {
    assert_eq!(
        ProofFormat::Standard.config(),
        AuthorizationProofConfig::standard()
    );
}

#[test]
fn test_every_format_proves_both_128s_schemes_and_keeps_the_leaves_invariant() {
    for format in ProofFormat::ALL {
        let config = format.config();
        assert_eq!(config.check_leaves(), Ok(()), "{format:?}");
        let schemes: Vec<SignatureScheme> = config.leaves.iter().map(|leaf| leaf.scheme).collect();
        assert_eq!(
            schemes,
            [
                SignatureScheme::SlhDsaSha2_128s,
                SignatureScheme::SlhBlake2s128s
            ],
            "{format:?}"
        );
        let key_schemes: Vec<SignatureScheme> = format
            .circuit_keys()
            .leaves
            .iter()
            .map(|leaf| leaf.scheme)
            .collect();
        assert_eq!(key_schemes, schemes, "{format:?}");
        // What a node takes a proof of the format to cover.
        let verifier = FormatVerifier::new(format);
        for (scheme, is_proven) in [
            (SignatureScheme::SlhDsaSha2_128s, true),
            (SignatureScheme::SlhBlake2s128s, true),
            (SignatureScheme::SlhDsaSha2_128f, false),
            (SignatureScheme::SlhBlake2s128f, false),
        ] {
            assert_eq!(
                verifier.proves_scheme(scheme),
                is_proven,
                "{format:?} {scheme:?}"
            );
        }
    }
    let [sha2_leaf, blake2s_leaf] = AuthorizationProofConfig::standard()
        .leaves
        .try_into()
        .expect("two leaves");
    assert_eq!(sha2_leaf.signatures, 65);
    assert_eq!(sha2_leaf.target_sizes.sha256_rounds, 1 << 22);
    assert_eq!(blake2s_leaf.signatures, 99);
    assert_eq!(blake2s_leaf.target_sizes.blake_g_gate, 1 << 25);
}

#[test]
fn test_the_insecure_test_format_is_one_signature_per_leaf_and_four_queries() {
    let config = ProofFormat::InsecureTest.config();
    let [sha2_leaf, blake2s_leaf] = config.leaves.as_slice() else {
        panic!("two leaves");
    };
    assert_eq!([sha2_leaf.signatures, blake2s_leaf.signatures], [1, 1]);
    assert_eq!(config.fri_params.n_queries, 4);
    assert_eq!(config.fri_params.pow_bits, 10);
    assert_eq!(config.fri_params.log_blowup_factor, 1);
    // The BLAKE2s leaf on a 2^19-row trace, the SHA2 leaf's rounds on 2^16, the folds on 2^18.
    assert_eq!(blake2s_leaf.target_sizes.blake_g_gate, 1 << 19);
    assert_eq!(sha2_leaf.target_sizes.sha256_rounds, 1 << 16);
    assert_eq!(config.fold_target_sizes.blake_g_gate, 1 << 18);
}

#[test]
fn test_a_pinned_digest_is_its_hex_digits_read_two_by_two() {
    let mut expected = [0u8; 32];
    expected[0] = 0x0a;
    expected[1] = 0xf5;
    expected[31] = 0x9c;
    assert_eq!(
        digest_of_hex(b"0af500000000000000000000000000000000000000000000000000000000009c"),
        expected
    );
}

#[test]
fn test_each_format_pins_keys_of_its_own() {
    // The first bytes of each, so that a pasted value is seen to have landed where it belongs;
    // that they are the circuits' is the prover workspace's test.
    let first_bytes = |format: ProofFormat| {
        let keys = format.circuit_keys();
        let mut bytes = Vec::new();
        for leaf in &keys.leaves {
            bytes.push(leaf.leaf_circuit_hash[..2].to_vec());
            bytes.push(leaf.leaf_fold_circuit_hash[..2].to_vec());
        }
        bytes.push(keys.fold_circuit_hash[..2].to_vec());
        bytes.push(keys.fold_root[..2].to_vec());
        bytes
    };
    assert_eq!(
        first_bytes(ProofFormat::Standard),
        [
            [0x06, 0xce],
            [0x01, 0x34],
            [0xe1, 0x12],
            [0x15, 0x8b],
            [0x89, 0x40],
            [0xa4, 0x55]
        ]
    );
    assert_eq!(
        first_bytes(ProofFormat::InsecureTest),
        [
            [0x14, 0xb4],
            [0xee, 0x6d],
            [0x0e, 0x4d],
            [0xc3, 0x07],
            [0x56, 0x31],
            [0xab, 0x38]
        ]
    );
    assert_eq!(
        ProofFormat::ALL,
        [ProofFormat::Standard, ProofFormat::InsecureTest]
    );
}
