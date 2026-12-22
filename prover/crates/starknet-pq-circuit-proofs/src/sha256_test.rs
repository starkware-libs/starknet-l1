//! SHA-256 examples for FIPS 180-4 from NIST's SHA256.pdf.
//! https://csrc.nist.gov/CSRC/media/Projects/Cryptographic-Standards-and-Guidelines/documents/examples/SHA256.pdf

use circuits::context::Context;
use circuits::ivalue::IValue;
use stwo::core::fields::qm31::QM31;

use super::{INITIAL_STATE, compress, sum};
use crate::byte_wires::{Word, guess_words};

#[test]
fn test_sha256_of_abc_and_a_changed_output_wire() {
    let mut context = Context::<QM31>::default();
    let state = INITIAL_STATE.map(|word| Word::const_u32(&mut context, word));
    let mut block = [0; 16];
    block[0] = 0x61626380;
    block[15] = 24;
    let message = block_wires(&mut context, &block);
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
    let first_words = std::array::from_fn(|index| u32::from_be_bytes(words[index]));
    let block = block_wires(&mut context, &first_words);
    let state = compress(&mut context, state, block);
    let mut last_block = [0; 16];
    last_block[15] = 448;
    let block = block_wires(&mut context, &last_block);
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
    let words = guess_words(&mut context, &[u32::MAX; 7]);
    let result = sum(&mut context, &words);
    assert_eq!(context.get(*result.raw()).unpack_u32(), 0xffff_fff9);
    assert!(context.finalize(false).is_circuit_valid());
}

fn block_wires(context: &mut Context<QM31>, block: &[u32; 16]) -> [Word; 16] {
    guess_words(context, block)
        .try_into()
        .unwrap_or_else(|_| panic!("one SHA-256 block"))
}
