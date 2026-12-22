//! SHA-256, FIPS 180-4 sections 4.1.2, 4.2.2, 5.1.1, 5.3.3 and 6.2.2: padding, and compression
//! of each block.
//!
//! A word is two range-checked 16-bit limbs in a single wire. The circuit uses the
//! prover's three-input XOR gate for Boolean operations. All shifts, rotations and
//! carries are constrained. A block's bytes are read as big-endian words.

use circuits::blake::triple_xor;
use circuits::context::{Context, Var};
use circuits::extract_bits::extract_bits;
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Constant, Guess, add, eq, mul, pointwise_mul, sub};
use circuits::wrappers::{M31Wrapper, U8Wrapper, U32_N_BYTES};
use itertools::zip_eq;

use crate::wires::{Byte, Limb, Word, constant_bytes, half, word_bytes};

/// Bytes of a block (FIPS 180-4 section 5.1.1).
pub(crate) const BLOCK_BYTES: usize = 64;

/// Bytes of the message's length in bits, which ends the padding.
const LENGTH_BYTES: usize = size_of::<u64>();

/// Words of the chaining state.
const STATE_WORDS: usize = 8;

/// The chaining state between blocks.
pub(crate) type State = [Word; STATE_WORDS];

/// SHA-256 starts the first block with these eight words (FIPS 180-4 section 5.3.3).
const INITIAL_STATE: [u32; STATE_WORDS] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// SHA-256 emits eight 32-bit words.
pub(crate) const DIGEST_BYTES: usize = STATE_WORDS * U32_N_BYTES;

// FIPS 180-4 section 4.2.2.
const ROUND_CONSTANTS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of `message`.
pub(crate) fn hash<Value: IValue>(
    context: &mut Context<Value>,
    message: Vec<Byte>,
) -> [Byte; DIGEST_BYTES] {
    let state = initial_state(context);
    finish(context, state, 0, message)
}

/// SHA-256 of a message whose first `num_compressed_blocks` blocks `state` holds the
/// compression of, from `rest`, the bytes after them.
pub(crate) fn finish<Value: IValue>(
    context: &mut Context<Value>,
    mut state: State,
    num_compressed_blocks: usize,
    mut rest: Vec<Byte>,
) -> [Byte; DIGEST_BYTES] {
    let bit_length = num_compressed_blocks
        .checked_mul(BLOCK_BYTES)
        .and_then(|num_bytes| num_bytes.checked_add(rest.len()))
        .and_then(|num_bytes| u64::try_from(num_bytes).ok())
        .and_then(|num_bytes| num_bytes.checked_mul(8))
        .expect("a circuit's message fits the SHA-256 length field");
    rest.push(U8Wrapper::from(0x80).constant(context));
    let zero = U8Wrapper::from(0).constant(context);
    while rest.len() % BLOCK_BYTES != BLOCK_BYTES - LENGTH_BYTES {
        rest.push(zero);
    }
    rest.extend(constant_bytes(context, &bit_length.to_be_bytes()));
    let (blocks, remainder) = rest.as_chunks::<BLOCK_BYTES>();
    assert!(remainder.is_empty(), "the padding ends on a block");
    for block in blocks {
        state = compress_block(context, state, block);
    }
    let digest: Vec<Byte> = state
        .into_iter()
        .flat_map(|word| word_bytes(context, word).into_iter().rev())
        .collect();
    digest.try_into().expect("eight words of four bytes")
}

/// The state SHA-256 starts from, as constant words.
pub(crate) fn initial_state<Value: IValue>(context: &mut Context<Value>) -> State {
    INITIAL_STATE.map(|word| Word::const_u32(context, word))
}

/// Compresses `block`, its bytes read as big-endian words.
pub(crate) fn compress_block<Value: IValue>(
    context: &mut Context<Value>,
    state: State,
    block: &[Byte; BLOCK_BYTES],
) -> State {
    let (chunks, []) = block.as_chunks::<U32_N_BYTES>() else {
        unreachable!("a block is a whole number of words");
    };
    let message = std::array::from_fn(|index| {
        let mut bytes = chunks[index];
        bytes.reverse();
        Word::from_bytes(context, bytes)
    });
    compress(context, state, message)
}

/// Constrain one compression and return the chaining state for the next block.
/// Each input word must already have two range-checked limbs.
fn compress<Value: IValue>(context: &mut Context<Value>, state: State, block: [Word; 16]) -> State {
    // Names and round order follow FIPS 180-4 section 6.2.2.
    let mut schedule = [block[0]; 64];
    schedule[..16].copy_from_slice(&block);
    for t in 16..64 {
        let sigma0 = small_sigma(context, schedule[t - 15], 7, 18, 3);
        let sigma1 = small_sigma(context, schedule[t - 2], 17, 19, 10);
        schedule[t] = sum(
            context,
            &[sigma1, schedule[t - 7], sigma0, schedule[t - 16]],
        );
    }

    let mut working_state = state;
    let zero = Word::const_u32(context, 0);
    for (constant, word) in zip_eq(ROUND_CONSTANTS, schedule) {
        let [a, b, c, d, e, f, g, h] = working_state;
        let sigma1 = big_sigma(context, e, 6, 11, 25);
        // Ch(e, f, g) = g XOR (e AND (f XOR g)).
        let difference = triple_xor(context, f, g, zero);
        let selected_bits = majority(context, e, difference, zero);
        let choice = triple_xor(context, g, selected_bits, zero);
        let round_constant = Word::const_u32(context, constant);
        let sigma0 = big_sigma(context, a, 2, 13, 22);
        let majority = majority(context, a, b, c);
        // Fold T1 and T2 into the two final sums. Only their low 32 bits matter.
        let next_a = sum(
            context,
            &[h, sigma1, choice, round_constant, word, sigma0, majority],
        );
        let next_e = sum(context, &[d, h, sigma1, choice, round_constant, word]);
        working_state = [next_a, a, b, c, next_e, e, f, g];
    }
    std::array::from_fn(|index| sum(context, &[state[index], working_state[index]]))
}

/// Constrain the low limb sum to result_low + 65536 * low_carry, and the high
/// limb sum plus low_carry to result_high + 65536 * high_carry. Both equations
/// are exact in M31 because each side is at most 8 * 65536 - 1.
/// The output limbs are 16-bit values, and both carries are three-bit values.
fn sum<Value: IValue>(context: &mut Context<Value>, terms: &[Word]) -> Word {
    assert!(
        (1..=7).contains(&terms.len()),
        "a SHA-256 sum has at most seven terms"
    );
    let mut total = context.zero();
    let mut value = 0_u64;
    let mut low_sum = 0_u32;
    for word in terms {
        total = add(context, total, *word.raw());
        let input = context.get(*word.raw()).unpack_u32();
        value = value
            .checked_add(u64::from(input))
            .expect("seven 32-bit terms fit in u64");
        low_sum = low_sum
            .checked_add(input & 0xffff)
            .expect("seven 16-bit limbs fit in u32");
    }
    // SHA-256 additions are modulo 2^32.
    let residue = u32::try_from(value & u64::from(u32::MAX)).expect("masked to 32 bits");
    let result = Value::pack_u32(residue).guess(context);
    let low_carry = carry(context, low_sum >> 16);
    let high_carry = carry(
        context,
        u32::try_from(value >> 32).expect("high half of u64"),
    );
    let carries = Word::from_limbs(context, low_carry, high_carry);
    let base = context.constant(qm31_from_u32s(1 << 16, 0, 0, 0));
    let overflow = mul(context, base, *carries.raw());
    let right = add(context, *result.raw(), overflow);
    let imaginary_unit = context.i();
    let carry_in = mul(context, imaginary_unit, *low_carry.raw());
    let left = add(context, total, carry_in);
    eq(context, left, right);
    result
}

/// A carry of at most seven: a guessed base-field value constrained to three bits.
fn carry<Value: IValue>(context: &mut Context<Value>, value: u32) -> Limb {
    let carry = M31Wrapper::from_m31(value.into()).guess(context);
    extract_bits(context, &carry, 3);
    // Three bits make at most seven.
    Limb::new_unsafe(*carry.raw())
}

/// Per bit, a + b + c = XOR(a,b,c) + 2 * Maj(a,b,c). This identity also
/// holds for each entire limb. A zero third input gives bitwise AND.
fn majority<Value: IValue>(context: &mut Context<Value>, a: Word, b: Word, c: Word) -> Word {
    let parity = triple_xor(context, a, b, c);
    let pair = add(context, *a.raw(), *b.raw());
    let total = add(context, pair, *c.raw());
    let twice = sub(context, total, *parity.raw());
    let half = half(context);
    Word::new_unsafe(mul(context, twice, half))
}

/// Swap the two 16-bit halves by multiplying (low - i * high) by i.
fn swap_limbs<Value: IValue>(context: &mut Context<Value>, word: Var) -> Var {
    let signs = context.constant(qm31_from_u32s(1, 0, 0, 0) - qm31_from_u32s(0, 1, 0, 0));
    let conjugate = pointwise_mul(context, word, signs);
    let imaginary_unit = context.i();
    mul(context, conjugate, imaginary_unit)
}

/// Rotate each limb's upper part down and move its low bits to the other limb.
/// For rotations over 16 bits the two destinations exchange places.
fn rotate_right<Value: IValue>(context: &mut Context<Value>, word: Word, count: u32) -> Word {
    let count = count % 32;
    let shift = count % 16;
    if shift == 0 {
        return if count == 0 {
            word
        } else {
            Word::new_unsafe(swap_limbs(context, *word.raw()))
        };
    }
    let mask = (1_u32 << shift) - 1;
    let mask_word = Word::const_u32(context, mask | (mask << 16));
    let zero = Word::const_u32(context, 0);
    let low_bits = majority(context, word, mask_word, zero);
    let upper_bits = sub(context, *word.raw(), *low_bits.raw());
    // In M31, 2^(31-shift) is the inverse of 2^shift. The mask makes division exact.
    let inverse = context.constant(qm31_from_u32s(1 << (31 - shift), 0, 0, 0));
    let scale = context.constant(qm31_from_u32s(1 << (16 - shift), 0, 0, 0));
    let down = mul(context, upper_bits, inverse);
    let up = mul(context, *low_bits.raw(), scale);
    let result = if count < 16 {
        let wrapped = swap_limbs(context, up);
        add(context, down, wrapped)
    } else {
        let wrapped = swap_limbs(context, down);
        add(context, wrapped, up)
    };
    Word::new_unsafe(result)
}

fn big_sigma<Value: IValue>(
    context: &mut Context<Value>,
    word: Word,
    first: u32,
    second: u32,
    third: u32,
) -> Word {
    let left = rotate_right(context, word, first);
    let middle = rotate_right(context, word, second);
    let right = rotate_right(context, word, third);
    triple_xor(context, left, middle, right)
}

fn small_sigma<Value: IValue>(
    context: &mut Context<Value>,
    word: Word,
    first: u32,
    second: u32,
    shift: u32,
) -> Word {
    let left = rotate_right(context, word, first);
    let middle = rotate_right(context, word, second);
    let rotation = rotate_right(context, word, shift);
    let keep = Word::const_u32(context, u32::MAX >> shift);
    let zero = Word::const_u32(context, 0);
    let right = majority(context, rotation, keep, zero);
    triple_xor(context, left, middle, right)
}

#[cfg(test)]
#[path = "sha256_test.rs"]
mod sha256_test;
