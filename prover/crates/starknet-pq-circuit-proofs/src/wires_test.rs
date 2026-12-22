//! The packing of constant bytes into words under a ledger tag's framing, against BLAKE2s itself,
//! the bytes of a word, and guessed bytes and nodes for the crate's tests.

#![expect(
    clippy::disallowed_types,
    reason = "checks the BLAKE2s gadget against BLAKE2s itself"
)]

use blake2::{Blake2s256, Digest as _};
use circuits::blake::blake2s_u32s;
use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::ops::Guess;
use circuits::utils::{le_u32s_from_bytes, words_from_bytes};
use circuits::wrappers::U8Wrapper;
use itertools::chain;
use starknet_pq_ledger_core::domain_tags::TX_HASH_TAG;
use starknet_pq_ledger_core::hash::domain_prefix;
use starknet_pq_ledger_core::slh_dsa::Node;
use stwo::core::fields::qm31::QM31;

use crate::wires::{Byte, NODE_WORDS, NodeWords, Word, constant_bytes, word_bytes};

/// `bytes` guessed as range-checked byte wires.
pub(crate) fn guessed_bytes(context: &mut Context<QM31>, bytes: &[u8]) -> Vec<Byte> {
    let values: Vec<U8Wrapper<QM31>> = bytes.iter().copied().map(U8Wrapper::from).collect();
    values.guess(context)
}

/// `node` as guessed words, little-endian.
pub(crate) fn node_wires(context: &mut Context<QM31>, node: &Node) -> NodeWords {
    let words: [u32; NODE_WORDS] = le_u32s_from_bytes(*node);
    words.map(QM31::pack_u32).guess(context)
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
fn test_the_bytes_of_constant_words_are_constants() {
    // Constants registered between guessed wires, as a circuit registers them: `word_bytes`
    // finds a constant by its wire, which relies on the registry's wires ascending.
    let mut context = Context::<QM31>::default();
    let values = [7_u32, 0x0102_0304, 0xdead_beef];
    let mut constant_words = Vec::new();
    for value in values {
        QM31::pack_u32(value.wrapping_add(1)).guess(&mut context);
        constant_words.push(Word::const_u32(&mut context, value));
    }
    for (word, value) in constant_words.into_iter().zip(values) {
        let bytes = word_bytes(&mut context, word);
        for (byte, expected) in bytes.into_iter().zip(value.to_le_bytes()) {
            assert!(
                context
                    .constants()
                    .values()
                    .any(|wire| wire.idx == byte.raw().idx),
                "a byte of {value:#x} is not a constant"
            );
            assert_eq!(context.get(*byte.raw()).unpack_u32(), u32::from(expected));
        }
    }
    let guessed: Word = QM31::pack_u32(0x0a0b_0c0d).guess(&mut context);
    let bytes = word_bytes(&mut context, guessed);
    assert_eq!(
        bytes.map(|byte| context.get(*byte.raw()).unpack_u32()),
        [0x0d, 0x0c, 0x0b, 0x0a]
    );
    assert!(context.finalize(false).is_circuit_valid());
}
