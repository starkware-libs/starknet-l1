//! The in-circuit ledger hash against the native one, on the same tags and data.

use circuits::context::Context;
use circuits::ivalue::IValue;
use starknet_pq_ledger_core::domain_tags::{ADDRESS_TAG, AUTHORIZATION_LIST_TAG};
use starknet_pq_ledger_core::{LedgerHash, LedgerHasher};
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::byte_wires_test::guessed_bytes;
use crate::ledger_hash::ledger_hash;

#[test]
fn test_ledger_hash_gadget_matches_the_native_ledger_hash() {
    // The two tags the leaf circuit hashes under, and data lengths on both sides of a word and
    // of a 64-byte block, the empty data included.
    for domain in [ADDRESS_TAG, AUTHORIZATION_LIST_TAG] {
        for num_bytes in [0, 1, 3, 4, 33, 63, 64, 65, 200] {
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
    }
}
