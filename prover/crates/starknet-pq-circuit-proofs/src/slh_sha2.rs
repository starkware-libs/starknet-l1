//! FIPS 205 section 11.2.1, SHA2 hashes for category 1 signatures.
//! Tree traversal uses little-endian words. SHA-256 reads big-endian words.

use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::ops::{Constant, Guess, eq};
use circuits::utils::words_from_bytes;
use circuits::wrappers::{U8Wrapper, U32_N_BYTES};
use starknet_pq_ledger_core::slh_blake2s::ADRS_WORDS;
use starknet_pq_ledger_core::slh_dsa::{N, Params};

use crate::byte_wires::{Byte, Word, constant_bytes};
use crate::sha256::{DIGEST_BYTES, INITIAL_STATE, compress};
use crate::slh_circuit::{KeyWords, NodeWords};

const BLOCK_BYTES: usize = 64;
const LENGTH_BYTES: usize = size_of::<u64>();

/// Reuse the chaining state after the public seed and 48 zero bytes.
pub(crate) struct Sha2Hashes {
    seeded: [Word; 8],
}

impl Sha2Hashes {
    pub(crate) fn new<Value: IValue>(context: &mut Context<Value>, seed: &NodeWords) -> Self {
        let mut block = little_endian_bytes(context, seed);
        let zero = U8Wrapper::from(0).constant(context);
        block.resize(BLOCK_BYTES, zero);
        let initial = INITIAL_STATE.map(|word| Word::const_u32(context, word));
        let seeded = compress_block(context, initial, &block);
        Self { seeded }
    }

    /// F, H and T use the same hash with different addresses and input lengths.
    pub(crate) fn hash<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        let mut input = compressed_address(context, adrs);
        input.extend(little_endian_bytes(context, values.as_flattened()));
        let digest = sha256(context, Some(self.seeded), input);
        words_from_bytes(context, &digest[..N])
            .try_into()
            .expect("one SLH node")
    }
}

/// H_msg uses MGF1 even when the requested output fits in one digest.
pub(crate) fn message_digest<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    randomizer: &NodeWords,
    key: &KeyWords,
    message: &[Byte],
) -> Vec<Word> {
    let mut seed = little_endian_bytes(context, randomizer);
    seed.extend(little_endian_bytes(context, &key.pk_seed));
    let mut input = seed.clone();
    input.extend(little_endian_bytes(context, &key.pk_root));
    input.extend_from_slice(message);
    seed.extend(sha256(context, None, input));
    let mut output = Vec::new();
    for counter in (0_u32..).take(params.digest_bytes.div_ceil(DIGEST_BYTES)) {
        let mut block = seed.clone();
        block.extend(constant_bytes(context, &counter.to_be_bytes()));
        output.extend(sha256(context, None, block));
    }
    words_from_bytes(context, &output[..params.digest_bytes])
}

/// FIPS 205 section 11.2, ADRSc. The shared traversal packs layer and type
/// into separate limbs of the first word and the key pair and chain or height
/// into separate limbs of the fourth word. Layer and type are byte constants.
fn compressed_address<Value: IValue>(
    context: &mut Context<Value>,
    [first, tree_low, tree_high, pair, last]: &[Word; ADRS_WORDS],
) -> Vec<Byte> {
    let [layer, _, kind, _] = word_bytes(context, *first);
    let [key_low, key_high, chain_low, chain_high] = word_bytes(context, *pair);
    let zero = U8Wrapper::from(0).constant(context);
    let mut address = vec![layer];
    address.extend(word_bytes(context, *tree_high).into_iter().rev());
    address.extend(word_bytes(context, *tree_low).into_iter().rev());
    address.extend([
        kind, zero, zero, key_high, key_low, zero, zero, chain_high, chain_low,
    ]);
    address.extend(word_bytes(context, *last).into_iter().rev());
    address
}

/// Finish an unseeded hash, or one with exactly one previously compressed seed block.
fn sha256<Value: IValue>(
    context: &mut Context<Value>,
    seeded: Option<[Word; 8]>,
    mut input: Vec<Byte>,
) -> Vec<Byte> {
    let prefix_len = if seeded.is_some() { BLOCK_BYTES } else { 0 };
    let bit_length = input
        .len()
        .checked_add(prefix_len)
        .and_then(|len| u64::try_from(len).ok())
        .and_then(|len| len.checked_mul(8))
        .expect("an SLH preimage fits the SHA-256 length field");
    input.push(U8Wrapper::from(0x80).constant(context));
    let zero = U8Wrapper::from(0).constant(context);
    while input.len() % BLOCK_BYTES != BLOCK_BYTES - LENGTH_BYTES {
        input.push(zero);
    }
    input.extend(constant_bytes(context, &bit_length.to_be_bytes()));
    let mut state =
        seeded.unwrap_or_else(|| INITIAL_STATE.map(|word| Word::const_u32(context, word)));
    let (blocks, remainder) = input.as_chunks::<BLOCK_BYTES>();
    assert!(remainder.is_empty(), "the padding ends on a block");
    for block in blocks {
        state = compress_block(context, state, block);
    }
    state
        .into_iter()
        .flat_map(|word| word_bytes(context, word).into_iter().rev())
        .collect()
}

fn compress_block<Value: IValue>(
    context: &mut Context<Value>,
    state: [Word; 8],
    block: &[Byte],
) -> [Word; 8] {
    let (chunks, remainder) = block.as_chunks::<U32_N_BYTES>();
    assert!(remainder.is_empty());
    assert_eq!(chunks.len(), BLOCK_BYTES / U32_N_BYTES);
    let message = std::array::from_fn(|index| {
        let mut bytes = chunks[index];
        bytes.reverse();
        Word::from_bytes(context, bytes)
    });
    compress(context, state, message)
}

fn little_endian_bytes<Value: IValue>(context: &mut Context<Value>, values: &[Word]) -> Vec<Byte> {
    values
        .iter()
        .flat_map(|&word| word_bytes(context, word))
        .collect()
}

/// Constrain each byte to its range and bind all four to the source word.
fn word_bytes<Value: IValue>(context: &mut Context<Value>, word: Word) -> [Byte; U32_N_BYTES] {
    // Context appends constants in wire allocation order. Match the wire itself,
    // never its witness value, so building without values gives the same circuit.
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
    let packed = Word::from_bytes(context, bytes);
    eq(context, *packed.raw(), *word.raw());
    bytes
}
