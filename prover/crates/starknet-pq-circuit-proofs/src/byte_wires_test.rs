//! Constant bytes packed under a ledger tag's framing, against BLAKE2s itself, and guessed bytes
//! for the crate's tests.

#![expect(
    clippy::disallowed_types,
    reason = "checks the BLAKE2s gadget against BLAKE2s itself"
)]

use blake2::{Blake2s256, Digest as _};
use circuits::blake::blake2s_u32s;
use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::ops::Guess;
use circuits::utils::words_from_bytes;
use circuits::wrappers::U8Wrapper;
use itertools::chain;
use starknet_pq_ledger_core::domain_tags::TX_HASH_TAG;
use starknet_pq_ledger_core::hash::domain_prefix;
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::{Byte, constant_bytes};

/// `bytes` guessed as range-checked byte wires.
pub(crate) fn guessed_bytes(context: &mut Context<QM31>, bytes: &[u8]) -> Vec<Byte> {
    let values: Vec<U8Wrapper<QM31>> = bytes.iter().copied().map(U8Wrapper::from).collect();
    values.guess(context)
}

#[test]
fn test_packed_words_hash_under_a_ledger_tag_framing() {
    let mut context = Context::<QM31>::default();
    let preimage_bytes: Vec<u8> = chain!(domain_prefix(TX_HASH_TAG), *b"x").collect();
    let preimage = constant_bytes(&mut context, &preimage_bytes);
    let packed = words_from_bytes(&mut context, &preimage);
    // The tag's 4-byte length, the tag, and one byte of data.
    assert_eq!(
        packed.len(),
        (4 + TX_HASH_TAG.as_str().len() + 1).div_ceil(4)
    );
    let digest = blake2s_u32s(&mut context, packed, preimage.len());
    let expected: [u8; 32] = Blake2s256::digest(&preimage_bytes).into();
    for (index, word) in expected.as_chunks::<4>().0.iter().enumerate() {
        let word = u32::from_le_bytes(*word);
        assert_eq!(
            context.get(*digest.0[index].raw()),
            *QM31::pack_u32(word).raw(),
            "word {index}"
        );
    }
    assert!(context.finalize(false).is_circuit_valid());
}
