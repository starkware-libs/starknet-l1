//! The aliases the circuits share over the circuit framework's wires, and the gadgets that make
//! and compare them: the word, limb, bit and byte aliases, constant bytes, equality of words, and
//! `half`, the inverse of two.
//!
//! A word is a `u32` in the in-circuit BLAKE2s form: one QM31 wire `(low_u16, high_u16, 0, 0)`,
//! that is `low + high · i`. A byte is a wire range-checked to `0..256`, the circuits crate's
//! `U8Wrapper`; bytes pack into words little-endian, as BLAKE2s reads its message. A bit is a
//! base-field wire constrained to 0 or 1, as the circuits crate's `extract_bits` gives them.

use circuits::context::{Context, Var};
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Constant, eq};
use circuits::wrappers::{M31Wrapper, U8Wrapper, U16Wrapper, U32Wrapper};
use itertools::zip_eq;

/// A `u32` word wire.
pub type Word = U32Wrapper<Var>;

/// A 16-bit limb wire, the half of a word: below `2^16` by its type.
pub type Limb = U16Wrapper<Var>;

/// A bit wire: a base-field value constrained to 0 or 1.
pub type Bit = M31Wrapper<Var>;

/// A byte wire.
pub type Byte = U8Wrapper<Var>;

/// `bytes` as constant wires.
pub fn constant_bytes<Value: IValue>(context: &mut Context<Value>, bytes: &[u8]) -> Vec<Byte> {
    bytes
        .iter()
        .map(|byte| U8Wrapper::from(*byte).constant(context))
        .collect()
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

/// The value 2⁻¹ in M31, `(2^31 − 1 + 1) / 2`, as a constant wire: multiplying an even value by it
/// halves the value exactly.
pub fn half<Value: IValue>(context: &mut Context<Value>) -> Var {
    context.constant(qm31_from_u32s(1 << 30, 0, 0, 0))
}

#[cfg(test)]
#[path = "byte_wires_test.rs"]
pub(crate) mod byte_wires_test;
