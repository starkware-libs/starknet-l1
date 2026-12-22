//! The word and bit gadgets against native values, and constant bytes packed under a ledger tag's
//! framing against BLAKE2s itself.

#![expect(
    clippy::disallowed_types,
    reason = "checks the BLAKE2s gadget against BLAKE2s itself"
)]

use blake2::{Blake2s256, Digest as _};
use circuits::blake::blake2s_u32s;
use circuits::context::Context;
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Guess, guess};
use circuits::utils::words_from_bytes;
use circuits::wrappers::U8Wrapper;
use itertools::chain;
use starknet_pq_ledger_core::domain_tags::TX_HASH_TAG;
use starknet_pq_ledger_core::hash::domain_prefix;
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::{
    Byte, MAX_FIELD_BITS, bits, constant_bytes, from_bits, word_bits, word_limbs,
};

/// `bytes` guessed as range-checked byte wires.
pub(crate) fn guessed_bytes(context: &mut Context<QM31>, bytes: &[u8]) -> Vec<Byte> {
    let values: Vec<U8Wrapper<QM31>> = bytes.iter().copied().map(U8Wrapper::from).collect();
    values.guess(context)
}

#[test]
fn test_limbs_and_bits_of_a_word() {
    let mut context = Context::<QM31>::default();
    let [word] = [0xa1b2_c3d4].map(QM31::pack_u32).guess(&mut context);
    let [low, high] = word_limbs(&mut context, word);
    assert_eq!(context.get(low), qm31_from_u32s(0xc3d4, 0, 0, 0));
    assert_eq!(context.get(high), qm31_from_u32s(0xa1b2, 0, 0, 0));
    let bit_vars = word_bits(&mut context, word);
    let bit_values: Vec<u32> = bit_vars
        .iter()
        .map(|bit| QM31::unpack_u32(&context.get(*bit)))
        .collect();
    let expected: Vec<u32> = (0..32)
        .map(|position| (0xa1b2_c3d4u32 >> position) & 1)
        .collect();
    assert_eq!(bit_values, expected);
    assert!(context.finalize(false).is_circuit_valid());
}

#[test]
fn test_a_value_past_its_bits_fails_the_circuit() {
    let mut context = Context::<QM31>::default();
    let value = guess(&mut context, qm31_from_u32s(16, 0, 0, 0));
    let _ = bits(&mut context, value, 4);
    assert!(!context.finalize(false).is_circuit_valid());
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

#[test]
fn test_thirty_bits_sum_below_the_modulus() {
    // 30 ones sum to 2^30 − 1, a canonical field element.
    assert_eq!(MAX_FIELD_BITS, 30);
    let mut context = Context::<QM31>::default();
    let one = context.one();
    let sum = from_bits(&mut context, &vec![one; MAX_FIELD_BITS]);
    assert_eq!(context.get(sum), qm31_from_u32s((1 << 30) - 1, 0, 0, 0));
}

#[test]
#[should_panic(expected = "a field element holds at most MAX_FIELD_BITS bits here")]
fn test_thirty_one_bits_are_refused() {
    // 31 ones would sum to 2^31 − 1, the M31 modulus, which is zero.
    let mut context = Context::<QM31>::default();
    let one = context.one();
    let _ = from_bits(&mut context, &vec![one; MAX_FIELD_BITS + 1]);
}
