//! The wire types the circuits share, over the circuit framework's wires, and the gadgets that make
//! and compare them: the word, limb, bit and byte aliases, the order of a word's bytes, an SLH node
//! and public key as words, constant bytes, the bytes of a word, equality of words, and the
//! inverse of two.
//!
//! A word is a `u32` in the in-circuit form of the circuits crate: one QM31 wire
//! `(low_u16, high_u16, 0, 0)`, that is `low + high · i`. A byte is a wire range-checked to
//! `0..256`, the circuits crate's `U8Wrapper`. Bytes pack into words in the order of the hash that
//! reads them ([`Endianness`]): little-endian for BLAKE2s, big-endian for SHA-256. A bit is a
//! base-field wire constrained to 0 or 1, as the circuits crate's `extract_bits` gives them.

use circuits::context::{Context, Var};
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Constant, Guess, eq};
use circuits::utils::{words_from_be_bytes, words_from_le_bytes};
use circuits::wrappers::{M31Wrapper, U8Wrapper, U16Wrapper, U32_N_BYTES, U32Wrapper};
use itertools::zip_eq;
use starknet_pq_ledger_core::slh_dsa::N;

/// A `u32` word wire.
pub type Word = U32Wrapper<Var>;

/// A 16-bit limb wire, the half of a word: below `2^16` by its type.
pub type Limb = U16Wrapper<Var>;

/// A bit wire: a base-field value constrained to 0 or 1.
pub type Bit = M31Wrapper<Var>;

/// A byte wire.
pub type Byte = U8Wrapper<Var>;

/// Words of an n-byte node.
pub const NODE_WORDS: usize = N / U32_N_BYTES;

/// An n-byte node as words.
pub type NodeWords = [Word; NODE_WORDS];

/// Bytes of an SLH public key: PK.seed, then PK.root.
pub const PUBLIC_KEY_BYTES: usize = 2 * N;

/// The order of a word's bytes: how a hash packs the bytes it reads into its words, and so how a
/// hash suite holds its nodes, keys, signatures and digests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endianness {
    /// The first byte is the least significant: BLAKE2s's words.
    LittleEndian,
    /// The first byte is the most significant: SHA-256's words (FIPS 180-4 Section 3.1).
    BigEndian,
}

impl Endianness {
    /// The words of `bytes`, the last padded with zero bytes after them.
    pub(crate) fn words<Value: IValue>(
        self,
        context: &mut Context<Value>,
        bytes: &[Byte],
    ) -> Vec<Word> {
        match self {
            Self::LittleEndian => words_from_le_bytes(context, bytes),
            Self::BigEndian => words_from_be_bytes(context, bytes),
        }
    }

    /// The words of `bytes`, natively, for a witness or a test: `bytes` must be whole words.
    pub(crate) fn native_words(self, bytes: &[u8]) -> Vec<u32> {
        let (words, []) = bytes.as_chunks::<U32_N_BYTES>() else {
            panic!("whole words");
        };
        let read = match self {
            Self::LittleEndian => u32::from_le_bytes,
            Self::BigEndian => u32::from_be_bytes,
        };
        words.iter().copied().map(read).collect()
    }

    /// Which of a word's bits, least significant first, is bit `bit_in_byte` of its byte
    /// `byte_in_word`, both counted as a byte string is read: the first byte first, and a byte's
    /// most significant bit first.
    pub(crate) const fn bit_index(self, byte_in_word: usize, bit_in_byte: usize) -> usize {
        let significance = match self {
            Self::LittleEndian => byte_in_word,
            Self::BigEndian => U32_N_BYTES - 1 - byte_in_word,
        };
        8 * significance + 7 - bit_in_byte
    }
}

/// A public key in the circuit: PK.seed and PK.root.
pub struct KeyWords {
    pub pk_seed: NodeWords,
    pub pk_root: NodeWords,
}

impl KeyWords {
    /// The two halves, PK.seed and PK.root, of an SLH public key's bytes, as words in `endianness`.
    pub fn from_bytes<Value: IValue>(
        context: &mut Context<Value>,
        public_key: &[Byte; PUBLIC_KEY_BYTES],
        endianness: Endianness,
    ) -> Self {
        let words = endianness.words(context, public_key);
        let (&[pk_seed, pk_root], []) = words.as_chunks::<NODE_WORDS>() else {
            unreachable!("a public key is two nodes");
        };
        Self { pk_seed, pk_root }
    }
}

/// `bytes` as constant wires.
pub(crate) fn constant_bytes<Value: IValue>(
    context: &mut Context<Value>,
    bytes: &[u8],
) -> Vec<Byte> {
    bytes
        .iter()
        .map(|byte| U8Wrapper::from(*byte).constant(context))
        .collect()
}

/// Constrains `left` and `right` to hold the same words.
pub(crate) fn assert_equal_words<Value: IValue>(
    context: &mut Context<Value>,
    left: &[Word],
    right: &[Word],
) {
    for (left_word, right_word) in zip_eq(left, right) {
        eq(context, *left_word.raw(), *right_word.raw());
    }
}

/// The bytes of `word`, least significant first: constants if `word` is a constant, else
/// guessed, each range-checked, and bound to `word`.
pub(crate) fn word_bytes<Value: IValue>(
    context: &mut Context<Value>,
    word: Word,
) -> [Byte; U32_N_BYTES] {
    // `Context::constant` allocates a constant's wire as it registers the constant, so the
    // registry's wires ascend (`test_the_bytes_of_constant_words_are_constants` holds it to
    // this). Match the wire itself, never its witness value, so building without values gives
    // the same circuit.
    let constants = context.constants();
    if let Ok(index) = constants.binary_search_by_key(&word.raw().idx, |_, wire| wire.idx) {
        let (constant, _) = constants
            .get_index(index)
            .expect("index of a registered constant");
        let bytes = constant.unpack_u32().to_le_bytes();
        return bytes.map(|byte| U8Wrapper::from(byte).constant(context));
    }
    let value = context.get(*word.raw()).unpack_u32();
    let bytes = value
        .to_le_bytes()
        .map(U8Wrapper::<Value>::from_u8)
        .guess(context);
    let packed = Word::from_le_bytes(context, bytes);
    eq(context, *packed.raw(), *word.raw());
    bytes
}

/// The value 2⁻¹ in M31, `(2^31 − 1 + 1) / 2`, as a constant wire: multiplying an even value by it
/// halves the value exactly.
pub(crate) fn half<Value: IValue>(context: &mut Context<Value>) -> Var {
    context.constant(qm31_from_u32s(1 << 30, 0, 0, 0))
}

#[cfg(test)]
#[path = "wires_test.rs"]
pub(crate) mod wires_test;
