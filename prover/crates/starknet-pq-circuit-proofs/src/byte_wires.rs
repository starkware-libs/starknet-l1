//! Byte, word and bit gadgets over the circuit framework's wires.
//!
//! A word is a `u32` in the in-circuit BLAKE2s form: one QM31 wire `(low_u16, high_u16, 0, 0)`,
//! that is `low + high · i`. A byte is a constant or a wire range-checked to `0..256`; bytes pack
//! into words little-endian, as BLAKE2s reads its message. A bit is a wire constrained to 0 or 1.

use circuits::blake::blake2s_u32s;
use circuits::context::{Context, Var};
use circuits::hash::HashValue;
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Guess, add, eq, guess, mul};
use circuits::wrappers::{U16Wrapper, U32_N_BYTES, U32Wrapper};
use stwo::core::fields::qm31::QM31;

/// A `u32` word wire.
pub type Word = U32Wrapper<Var>;

/// A byte of a hash preimage: a constant, or a wire whose value is range-checked to `0..256`.
#[derive(Clone, Copy, Debug)]
pub enum Byte {
    Constant(u8),
    Wire(Var),
}

/// `bytes` as constants.
pub fn constant_bytes(bytes: &[u8]) -> Vec<Byte> {
    bytes.iter().copied().map(Byte::Constant).collect()
}

/// Guesses each of `bytes` as a wire range-checked to `0..256`. The byte and 255 minus the byte
/// are each guessed as a 16-bit value, and their sum is constrained to 255: a byte of 256 or more
/// would need a complement past `2^16`, which the 16-bit check rejects.
pub fn guess_bytes<Value: IValue>(context: &mut Context<Value>, bytes: &[u8]) -> Vec<Byte> {
    let max_byte = context.constant(qm31_from_u32s(255, 0, 0, 0));
    bytes
        .iter()
        .map(|byte| {
            let value = guess_u16(context, u32::from(*byte));
            let complement = guess_u16(context, 255 - u32::from(*byte));
            let sum = add(context, value, complement);
            eq(context, sum, max_byte);
            Byte::Wire(value)
        })
        .collect()
}

/// Guesses `value` as a wire range-checked to `0..2^16`.
fn guess_u16<Value: IValue>(context: &mut Context<Value>, value: u32) -> Var {
    let value = U16Wrapper::new_unsafe(Value::from_qm31(qm31_from_u32s(value, 0, 0, 0)));
    *value.guess(context).raw()
}

/// Guesses each of `values` as a word whose two limbs are range-checked to `0..2^16`.
pub fn guess_words<Value: IValue>(context: &mut Context<Value>, values: &[u32]) -> Vec<Word> {
    values
        .iter()
        .map(|value| {
            U32Wrapper::<Value>::from_u32wrapper_qm31(QM31::pack_u32(*value)).guess(context)
        })
        .collect()
}

/// The word with limbs `low` and `high`, each a field element below `2^16`: `low + high · i`.
pub fn pack_limbs<Value: IValue>(context: &mut Context<Value>, low: Var, high: Var) -> Word {
    let imaginary_unit = context.i();
    let high_part = mul(context, high, imaginary_unit);
    U32Wrapper::new_unsafe(add(context, low, high_part))
}

/// The word whose value is the field element `value`, below `2^16`: its low limb, with a zero
/// high limb.
pub fn small_word(value: Var) -> Word {
    U32Wrapper::new_unsafe(value)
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

/// Constrains `bit` to 0 or 1: in a field, `b · b = b` has no other solution.
pub fn assert_bit<Value: IValue>(context: &mut Context<Value>, bit: Var) {
    let square = mul(context, bit, bit);
    eq(context, square, bit);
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

/// Packs `bytes` into little-endian 32-bit words, the last zero-padded.
pub fn words<Value: IValue>(context: &mut Context<Value>, bytes: &[Byte]) -> Vec<Word> {
    bytes
        .chunks(U32_N_BYTES)
        .map(|chunk| {
            let mut word = [Byte::Constant(0); U32_N_BYTES];
            word[..chunk.len()].copy_from_slice(chunk);
            word_from_bytes(context, word)
        })
        .collect()
}

/// The word of four little-endian bytes.
pub fn word_from_bytes<Value: IValue>(
    context: &mut Context<Value>,
    [byte_0, byte_1, byte_2, byte_3]: [Byte; U32_N_BYTES],
) -> Word {
    if let [
        Byte::Constant(value_0),
        Byte::Constant(value_1),
        Byte::Constant(value_2),
        Byte::Constant(value_3),
    ] = [byte_0, byte_1, byte_2, byte_3]
    {
        return Word::const_u32(
            context,
            u32::from_le_bytes([value_0, value_1, value_2, value_3]),
        );
    }
    let low = limb(context, byte_0, byte_1);
    let high = limb(context, byte_2, byte_3);
    pack_limbs(context, low, high)
}

/// The 16-bit limb `low + 256 * high`.
fn limb<Value: IValue>(context: &mut Context<Value>, low: Byte, high: Byte) -> Var {
    if let (Byte::Constant(low), Byte::Constant(high)) = (low, high) {
        let value = u32::from(low) + 256 * u32::from(high);
        return context.constant(qm31_from_u32s(value, 0, 0, 0));
    }
    let low = wire(context, low);
    let high = wire(context, high);
    let base = context.constant(qm31_from_u32s(256, 0, 0, 0));
    let high_part = mul(context, high, base);
    add(context, low, high_part)
}

fn wire<Value: IValue>(context: &mut Context<Value>, byte: Byte) -> Var {
    match byte {
        Byte::Wire(var) => var,
        Byte::Constant(value) => context.constant(qm31_from_u32s(u32::from(value), 0, 0, 0)),
    }
}

/// The in-circuit BLAKE2s of `bytes`.
pub fn hash_bytes<Value: IValue>(context: &mut Context<Value>, bytes: &[Byte]) -> HashValue<Var> {
    let message_words = words(context, bytes);
    blake2s_u32s(context, message_words, bytes.len())
}

/// A BLAKE2s message built from word-aligned runs of words and runs of bytes, so values already
/// held as words are hashed without splitting them into bytes.
#[derive(Default)]
pub struct Message {
    words: Vec<Word>,
    pending_bytes: Vec<Byte>,
    num_bytes: usize,
}

impl Message {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends `bytes`, packing each word as it fills.
    pub fn push_bytes<Value: IValue>(&mut self, context: &mut Context<Value>, bytes: &[Byte]) {
        self.num_bytes += bytes.len();
        self.pending_bytes.extend_from_slice(bytes);
        let num_whole = self.pending_bytes.len() / U32_N_BYTES * U32_N_BYTES;
        let whole: Vec<Byte> = self.pending_bytes.drain(..num_whole).collect();
        let packed = words(context, &whole);
        self.words.extend(packed);
    }

    /// Appends `words`, which must start on a word boundary.
    pub fn push_words(&mut self, words: &[Word]) {
        assert!(
            self.pending_bytes.is_empty(),
            "words start on a word boundary"
        );
        self.num_bytes += words.len() * U32_N_BYTES;
        self.words.extend_from_slice(words);
    }

    /// The in-circuit BLAKE2s of the message.
    pub fn hash<Value: IValue>(mut self, context: &mut Context<Value>) -> HashValue<Var> {
        let tail = words(context, &self.pending_bytes);
        self.words.extend(tail);
        blake2s_u32s(context, self.words, self.num_bytes)
    }
}

/// Constrains `left` and `right` to hold the same words.
pub fn assert_equal_words<Value: IValue>(
    context: &mut Context<Value>,
    left: &[Word],
    right: &[Word],
) {
    assert_eq!(left.len(), right.len(), "words compared pairwise");
    for (left_word, right_word) in left.iter().zip(right) {
        eq(context, *left_word.raw(), *right_word.raw());
    }
}

#[cfg(test)]
#[path = "byte_wires_test.rs"]
mod byte_wires_test;
