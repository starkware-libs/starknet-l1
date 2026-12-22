//! The in-circuit ledger hash against the native one, on the same tags and data.

use circuits::context::Context;
use circuits::ivalue::IValue;
use starknet_pq_authorization_proof::AUTHORIZATION_ENTRY_BYTES;
use starknet_pq_ledger_core::domain_tags::{ADDRESS_TAG, AUTHORIZATION_LIST_TAG};
use starknet_pq_ledger_core::hash::domain_prefix;
use starknet_pq_ledger_core::{DomainTag, LedgerHash, LedgerHasher};
use stwo::core::fields::qm31::QM31;

use crate::AuthorizationProofConfig;
use crate::ledger_hash::ledger_hash;
use crate::wires::wires_test::guessed_bytes;

#[test]
fn test_ledger_hash_gadget_matches_the_native_ledger_hash() {
    // The two tags the leaf circuit hashes under, and data lengths around a word and around one
    // and two 64-byte blocks of the whole preimage (the tag's framing first), the empty data
    // included.
    for domain in [ADDRESS_TAG, AUTHORIZATION_LIST_TAG] {
        let prefix_len = domain_prefix(domain).len();
        for num_bytes in [
            0,
            1,
            3,
            4,
            64 - prefix_len - 1,
            64 - prefix_len,
            64 - prefix_len + 1,
            128 - prefix_len - 1,
            128 - prefix_len,
            128 - prefix_len + 1,
            200,
        ] {
            assert_ledger_hash_matches(domain, num_bytes);
        }
    }
}

#[test]
fn test_ledger_hash_matches_native_on_the_standard_leaf_list_length() {
    // The standard leaf hashes its list of entries, a transaction hash and a key hash each.
    let num_bytes = AuthorizationProofConfig::STANDARD.leaf_signatures * AUTHORIZATION_ENTRY_BYTES;
    assert_ledger_hash_matches(AUTHORIZATION_LIST_TAG, num_bytes);
}

/// Checks the gadget's hash of `num_bytes` bytes of data under `domain` against the native one,
/// and that the circuit holds.
fn assert_ledger_hash_matches(domain: DomainTag, num_bytes: usize) {
    let data: Vec<u8> = (0..num_bytes)
        .map(|index| u8::try_from((index * 41 + 5) % 256).expect("below 256"))
        .collect();
    let mut context = Context::<QM31>::new();
    let data_bytes = guessed_bytes(&mut context, &data);
    let digest = ledger_hash(&mut context, domain, &data_bytes);
    let expected = LedgerHasher::hash(domain, &data);
    for (index, word) in expected.as_bytes().as_chunks::<4>().0.iter().enumerate() {
        let word = u32::from_le_bytes(*word);
        assert_eq!(
            context.get(*digest.0[index].raw()),
            *QM31::pack_u32(word).raw(),
            "{} with {num_bytes} bytes, word {index}",
            domain.as_str()
        );
    }
    context.set_outputs(&digest);
    assert!(
        context.finalize(false).is_circuit_valid(),
        "{} with {num_bytes} bytes",
        domain.as_str()
    );
}
