//! Word and bit gadgets over the circuit framework's wires, and constant bytes.
//!
//! A word is a `u32` in the in-circuit BLAKE2s form: one QM31 wire `(low_u16, high_u16, 0, 0)`,
//! that is `low + high · i`. A byte is a wire range-checked to `0..256`, the circuits crate's
//! `U8Wrapper`; bytes pack into words little-endian, as BLAKE2s reads its message. A bit is a
//! wire constrained to 0 or 1.

use circuits::context::{Context, Var};
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Constant, Guess, add, eq, guess, mul};
use circuits::wrappers::{U8Wrapper, U16Wrapper, U32Wrapper};
use itertools::zip_eq;

/// A `u32` word wire.
pub type Word = U32Wrapper<Var>;

/// A byte wire.
pub type Byte = U8Wrapper<Var>;

/// `bytes` as constant wires.
pub fn constant_bytes<Value: IValue>(context: &mut Context<Value>, bytes: &[u8]) -> Vec<Byte> {
    bytes
        .iter()
        .map(|byte| U8Wrapper::from(*byte).constant(context))
        .collect()
}

/// The word with limbs `low` and `high`, each a field element below `2^16`: `low + high · i`.
pub fn pack_limbs<Value: IValue>(context: &mut Context<Value>, low: Var, high: Var) -> Word {
    let imaginary_unit = context.i();
    let high_part = mul(context, high, imaginary_unit);
    U32Wrapper::new_unsafe(add(context, low, high_part))
}

/// The two limbs of `word`, low then high, guessed as range-checked 16-bit wires and constrained
/// to pack back into `word`.
pub fn word_limbs<Value: IValue>(context: &mut Context<Value>, word: Word) -> [Var; 2] {
    let value = Value::unpack_u32(&context.get(*word.raw()));
    let low = guess_u16(context, value & 0xffff);
    let high = guess_u16(context, value >> 16);
    let packed = pack_limbs(context, low, high);
    eq(context, *packed.raw(), *word.raw());
    [low, high]
}

/// Guesses `value` as a wire range-checked to `0..2^16`.
fn guess_u16<Value: IValue>(context: &mut Context<Value>, value: u32) -> Var {
    let value = U16Wrapper::new_unsafe(Value::from_qm31(qm31_from_u32s(value, 0, 0, 0)));
    *value.guess(context).raw()
}

/// Constrains `bit` to 0 or 1: in a field, `b · b = b` has no other solution.
pub fn assert_bit<Value: IValue>(context: &mut Context<Value>, bit: Var) {
    let square = mul(context, bit, bit);
    eq(context, square, bit);
}

/// The value 2⁻¹ in M31, `(2^31 − 1 + 1) / 2`, as a constant wire: multiplying an even value by it
/// halves the value exactly.
pub fn half<Value: IValue>(context: &mut Context<Value>) -> Var {
    context.constant(qm31_from_u32s(1 << 30, 0, 0, 0))
}

/// Most bits [`from_bits`] and [`bits`] take: 30. Thirty-one bits would sum to as much as
/// `2^31 − 1`, the M31 modulus, which is 0, so zero would have two decompositions.
pub const MAX_FIELD_BITS: usize = 30;

/// The `num_bits` low bits of the field element `value`, least significant first, each
/// constrained to 0 or 1, and constrained to sum to `value`: so `value` is below `2^num_bits`.
/// `num_bits` is at most [`MAX_FIELD_BITS`].
pub fn bits<Value: IValue>(context: &mut Context<Value>, value: Var, num_bits: usize) -> Vec<Var> {
    let number = Value::unpack_u32(&context.get(value));
    let bit_vars: Vec<Var> = (0..num_bits)
        .map(|position| {
            let bit = guess(
                context,
                Value::from_qm31(qm31_from_u32s((number >> position) & 1, 0, 0, 0)),
            );
            assert_bit(context, bit);
            bit
        })
        .collect();
    let sum = from_bits(context, &bit_vars);
    eq(context, sum, value);
    bit_vars
}

/// The 32 bits of `word`, least significant first.
pub fn word_bits<Value: IValue>(context: &mut Context<Value>, word: Word) -> Vec<Var> {
    let [low, high] = word_limbs(context, word);
    let mut word_bits = bits(context, low, 16);
    word_bits.extend(bits(context, high, 16));
    word_bits
}

/// `Σ bits[t] · 2^t`, with `bits` least significant first and at most [`MAX_FIELD_BITS`] of them.
pub fn from_bits<Value: IValue>(context: &mut Context<Value>, bits: &[Var]) -> Var {
    assert!(
        bits.len() <= MAX_FIELD_BITS,
        "a field element holds at most MAX_FIELD_BITS bits here"
    );
    let mut sum = context.zero();
    for (position, bit) in bits.iter().enumerate() {
        let weight = context.constant(qm31_from_u32s(1 << position, 0, 0, 0));
        let term = mul(context, *bit, weight);
        sum = add(context, sum, term);
    }
    sum
}

/// The word whose value is `Σ bits[t] · 2^t`, with `bits` least significant first and at most 32
/// of them.
pub fn word_from_bits<Value: IValue>(context: &mut Context<Value>, bits: &[Var]) -> Word {
    assert!(bits.len() <= 32, "a word holds 32 bits");
    let split = bits.len().min(16);
    let low = from_bits(context, &bits[..split]);
    let high = from_bits(context, &bits[split..]);
    pack_limbs(context, low, high)
}

/// Constrains `left` and `right` to hold the same words.
pub fn assert_equal_words<Value: IValue>(
    context: &mut Context<Value>,
    left: &[Word],
    right: &[Word],
) {
    for (left_word, right_word) in zip_eq(left, right) {
        eq(context, *left_word.raw(), *right_word.raw());
    }
}

#[cfg(test)]
#[path = "byte_wires_test.rs"]
pub(crate) mod byte_wires_test;
