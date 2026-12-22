//! SHA-256 examples for FIPS 180-4 from NIST's SHA256.pdf.
//! https://csrc.nist.gov/CSRC/media/Projects/Cryptographic-Standards-and-Guidelines/documents/examples/SHA256.pdf

use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::ops::Guess;
use stwo::core::fields::qm31::QM31;

use super::{
    BLOCK_BYTES, INITIAL_STATE, carry, compress, compress_block, finish, hash, initial_state, sum,
};
use crate::wires::Word;
use crate::wires::wires_test::guessed_bytes;

#[test]
fn test_sha256_of_abc_and_a_changed_output_wire() {
    let mut context = Context::<QM31>::default();
    let state = INITIAL_STATE.map(|word| Word::const_u32(&mut context, word));
    let mut block = [0; 16];
    block[0] = 0x61626380;
    block[15] = 24;
    let message = block.map(QM31::pack_u32).guess(&mut context);
    let digest = compress(&mut context, state, message);
    assert_eq!(
        digest.map(|word| context.get(*word.raw()).unpack_u32()),
        // NIST SHA256.pdf, One Block Message Sample ("abc"), page 3.
        [
            0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61,
            0xf20015ad
        ]
    );
    let context = context.finalize(false);
    assert!(context.is_circuit_valid());
    let mut values = context.values().clone();
    values[digest[0].raw().idx] = *QM31::pack_u32(0xba7816be).raw();
    assert!(context.circuit().check(&values).is_err());
}

#[test]
fn test_sha256_chains_two_blocks_for_the_56_byte_vector() {
    let mut context = Context::<QM31>::default();
    let state = INITIAL_STATE.map(|word| Word::const_u32(&mut context, word));
    let mut first_block = [0_u8; 64];
    first_block[..56].copy_from_slice(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
    first_block[56] = 0x80;
    let (words, _) = first_block.as_chunks::<4>();
    let first_words: [u32; 16] = std::array::from_fn(|index| u32::from_be_bytes(words[index]));
    let block = first_words.map(QM31::pack_u32).guess(&mut context);
    let state = compress(&mut context, state, block);
    let mut last_block = [0; 16];
    last_block[15] = 448;
    let block = last_block.map(QM31::pack_u32).guess(&mut context);
    let digest = compress(&mut context, state, block);
    assert_eq!(
        digest.map(|word| context.get(*word.raw()).unpack_u32()),
        // NIST SHA256.pdf, Two Block Message Sample (56 bytes), page 6.
        [
            0x248d6a61, 0xd20638b8, 0xe5c02693, 0x0c3e6039, 0xa33ce459, 0x64ff2167, 0xf6ecedd4,
            0x19db06c1
        ]
    );
    assert!(context.finalize(false).is_circuit_valid());
}

#[test]
fn test_seven_maximum_words_carry_six_out_of_both_limbs() {
    let mut context = Context::<QM31>::default();
    let words = [u32::MAX; 7].map(QM31::pack_u32).guess(&mut context);
    let result = sum(&mut context, &words);
    assert_eq!(context.get(*result.raw()).unpack_u32(), 0xffff_fff9);
    assert!(context.finalize(false).is_circuit_valid());
}

#[test]
fn test_a_carry_of_seven_holds_and_eight_fails_the_circuit() {
    // Seven 32-bit terms carry at most six out of a limb; three bits bound a carry by seven.
    for (value, is_valid) in [(7, true), (8, false)] {
        let mut context = Context::<QM31>::default();
        let carry_limb = carry(&mut context, value);
        assert_eq!(context.get(*carry_limb.raw()).unpack_u32(), value);
        assert_eq!(
            context.finalize(false).is_circuit_valid(),
            is_valid,
            "carry {value}"
        );
    }
}

#[test]
fn test_hash_pads_the_nist_examples() {
    // NIST SHA256.pdf: "abc" pads to one block, the 56-byte message to two.
    for (message, expected) in [
        (
            &b"abc"[..],
            [
                0xba7816bf, 0x8f01cfea, 0x414140de, 0x5dae2223, 0xb00361a3, 0x96177a9c, 0xb410ff61,
                0xf20015ad,
            ],
        ),
        (
            &b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
            [
                0x248d6a61, 0xd20638b8, 0xe5c02693, 0x0c3e6039, 0xa33ce459, 0x64ff2167, 0xf6ecedd4,
                0x19db06c1,
            ],
        ),
    ] {
        let mut context = Context::<QM31>::default();
        let message_bytes = guessed_bytes(&mut context, message);
        let digest = hash(&mut context, message_bytes);
        let digest_values = digest.map(|byte| context.get(*byte.raw()).unpack_u32());
        let expected_bytes: Vec<u32> = expected
            .map(u32::to_be_bytes)
            .as_flattened()
            .iter()
            .copied()
            .map(u32::from)
            .collect();
        assert_eq!(
            digest_values.to_vec(),
            expected_bytes,
            "{} bytes",
            message.len()
        );
        assert!(context.finalize(false).is_circuit_valid());
    }
}

#[test]
fn test_finishing_after_a_compressed_block_is_hashing_the_whole_message() {
    // Rest lengths that leave room for the padding in their last block and that do not.
    for num_rest_bytes in [0, 55, 56, 64] {
        let message: Vec<u8> = (0..BLOCK_BYTES + num_rest_bytes)
            .map(|index| u8::try_from(index * 13 % 256).expect("below 256"))
            .collect();
        let mut context = Context::<QM31>::default();
        let message_bytes = guessed_bytes(&mut context, &message);
        let whole = hash(&mut context, message_bytes.clone());
        let (first_block, rest) = message_bytes.split_first_chunk::<BLOCK_BYTES>().unwrap();
        let state = initial_state(&mut context);
        let state = compress_block(&mut context, state, first_block);
        let finished = finish(&mut context, state, 1, rest.to_vec());
        assert_eq!(
            finished.map(|byte| context.get(*byte.raw())),
            whole.map(|byte| context.get(*byte.raw())),
            "{num_rest_bytes} bytes after the block"
        );
        assert!(context.finalize(false).is_circuit_valid());
    }
}
