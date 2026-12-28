//! The SHA2 hash suite of SLH-DSA-SHA2 in the circuit: FIPS 205 Section 11.2.1, the hashes of
//! category 1 signatures (n = 16), on the SHA-256 gates. The suite's words are SHA-256's
//! ([`Endianness::BigEndian`]): word `i` of a node, the key or the signature holds its bytes `4i`
//! to `4i + 3`, the first most significant, and a digest's words are its own.
//!
//! F, H and T_l are `Trunc_n(SHA-256(PK.seed || toByte(0, 64 − n) || ADRSc || M))`. Their first
//! block, PK.seed and 48 zero bytes, is compressed once per key (`seeded`). ADRSc, the compressed
//! address, is 22 bytes: it ends two bytes into a word, so every word of the message after it
//! holds the low limb of one message word and the high limb of the next (`shifted`), and the
//! padding's `0x80` byte follows the last message word's low limb in the same way. H_msg is
//! `MGF1-SHA-256(R || PK.seed || SHA-256(R || PK.seed || PK.root || M), m)`.

use std::cell::RefCell;
use std::collections::HashMap;

use circuits::context::Context;
use circuits::hash::DIGEST_N_WORDS;
use circuits::ivalue::IValue;
use circuits::ops::Constant;
use circuits::sha256::{SHA256_BLOCK_N_BYTES, SHA256_IV, sha256_compress, sha256_u32s};
use circuits::utils::words_from_be_bytes;
use circuits::wrappers::{U8Wrapper, U32_N_BYTES};
use itertools::chain;
use starknet_pq_ledger_core::slh_blake2s::ADRS_WORDS;
use starknet_pq_ledger_core::slh_dsa::{N, Params};

use crate::slh_circuit::SlhHashes;
use crate::wires::{Byte, Endianness, KeyWords, Limb, NODE_WORDS, NodeWords, Word, word_bytes};

/// Words of a SHA-256 block.
const BLOCK_WORDS: usize = SHA256_BLOCK_N_BYTES / U32_N_BYTES;

/// Words of a SHA-256 chaining state, and of a digest.
const STATE_WORDS: usize = DIGEST_N_WORDS;

/// Bytes of a SHA-256 digest.
const SHA256_DIGEST_BYTES: usize = STATE_WORDS * U32_N_BYTES;

/// Bytes of ADRSc, the compressed address (FIPS 205 Section 11.2.1): the layer's low byte, the
/// tree's low 8 bytes, the type's low byte, and the key pair, chain or height and hash or index
/// words, 4 bytes each, all big-endian.
const ADRSC_BYTES: usize = 22;

/// Words of ADRSc up to the hash or index word, which shares a word with the message.
const ADRSC_WHOLE_WORDS: usize = 5;

/// Words of the message's bit length, which ends a SHA-256 message (FIPS 180-4 Section 5.1.1).
const LENGTH_WORDS: usize = 2;

/// The bytes the padding adds at the least: the `0x80` byte and the length.
const MIN_PADDING_BYTES: usize = 1 + LENGTH_WORDS * U32_N_BYTES;

/// The chaining state of a SHA-256 hash between blocks.
type State = [Word; STATE_WORDS];

/// The SHA2 suite under one PK.seed.
pub(crate) struct Sha2Hashes {
    /// The chaining state after the first block of every F, H and T_l: PK.seed and 48 zero bytes.
    seeded: State,
    /// The three words of ADRSc that hold the layer, the tree and the type, for each tree the
    /// traversal built an address for, by the wires of the address's layer-and-type word and its
    /// two tree words. The traversal builds those three words once per tree, so the suite reads
    /// their bytes once per tree too.
    adrsc_tree_words: RefCell<HashMap<[usize; 3], [Word; 3]>>,
}

impl SlhHashes for Sha2Hashes {
    const ENDIANNESS: Endianness = Endianness::BigEndian;

    fn new<Value: IValue>(context: &mut Context<Value>, pk_seed: &NodeWords) -> Self {
        let zero = Word::const_u32(context, 0);
        let mut block = [zero; BLOCK_WORDS];
        block[..NODE_WORDS].copy_from_slice(pk_seed);
        let initial = SHA256_IV.map(|word| Word::const_u32(context, word));
        Self {
            seeded: sha256_compress(context, initial, block),
            adrsc_tree_words: RefCell::new(HashMap::new()),
        }
    }

    /// `MGF1-SHA-256(R || PK.seed || SHA-256(R || PK.seed || PK.root || M), m)`, in words, with
    /// the unused low bytes of the last word ignored.
    fn h_msg<Value: IValue>(
        context: &mut Context<Value>,
        params: &Params,
        randomizer: &NodeWords,
        key: &KeyWords,
        message: &[Byte],
    ) -> Vec<Word> {
        // The three nodes are whole words, so the message starts on a word.
        let message_words = words_from_be_bytes(context, message);
        let input: Vec<Word> = chain!(randomizer, &key.pk_seed, &key.pk_root, &message_words)
            .copied()
            .collect();
        let digest = sha256_u32s(context, &input, 3 * N + message.len());
        // MGF1 (RFC 8017 Appendix B.2.1): SHA-256 of the seed and a big-endian counter, per digest
        // of output.
        let mut output = Vec::new();
        for counter in (0_u32..).take(params.digest_bytes.div_ceil(SHA256_DIGEST_BYTES)) {
            let counter_word = Word::const_u32(context, counter);
            let block: Vec<Word> = chain!(randomizer, &key.pk_seed, &digest.0, [&counter_word])
                .copied()
                .collect();
            output.extend(sha256_u32s(context, &block, block.len() * U32_N_BYTES).0);
        }
        output.truncate(params.digest_bytes.div_ceil(U32_N_BYTES));
        output
    }

    fn f<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        value: &NodeWords,
    ) -> NodeWords {
        self.hash(context, adrs, std::slice::from_ref(value))
    }

    fn h<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        left: &NodeWords,
        right: &NodeWords,
    ) -> NodeWords {
        self.hash(context, adrs, &[*left, *right])
    }

    fn t<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        self.hash(context, adrs, values)
    }
}

impl Sha2Hashes {
    /// `Trunc_n(SHA-256(PK.seed || toByte(0, 64 − n) || ADRSc || values))`: F, H and T_l differ
    /// only in their address and in how many values they take.
    fn hash<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        let (address, hash_or_index) = self.compressed_address(context, adrs);
        let message = values.as_flattened();
        // The bytes after the seed block, and the blocks they and the padding take.
        let num_message_bytes = ADRSC_BYTES + message.len() * U32_N_BYTES;
        let num_blocks = (num_message_bytes + MIN_PADDING_BYTES).div_ceil(SHA256_BLOCK_N_BYTES);
        let num_words = num_blocks * BLOCK_WORDS;
        let mut words = Vec::with_capacity(num_words);
        words.extend(address);
        // The word after the whole address words holds the hash or index and the first message
        // word's high limb; each word after that, a message word's low limb and the next's high
        // limb; the last, the last message word's low limb and the padding's `0x80` byte.
        let mut carried_limb = hash_or_index;
        for word in message {
            let high_limb = word.high(context);
            words.push(shifted(context, carried_limb, high_limb));
            carried_limb = word.low(context);
        }
        let padding_start = Limb::const_u16(context, 0x8000);
        words.push(shifted(context, carried_limb, padding_start));
        // Building the circuit, not proving: the check costs nothing per proof.
        assert!(
            words.len() + LENGTH_WORDS <= num_words,
            "the padding fits its blocks"
        );
        let zero = Word::const_u32(context, 0);
        words.resize(num_words - LENGTH_WORDS, zero);
        // The length in bits of the whole message, seed block included, fits one word.
        let bit_length = u32::try_from(8 * (SHA256_BLOCK_N_BYTES + num_message_bytes))
            .expect("an SLH hash input is under 2^29 bytes");
        words.push(zero);
        words.push(Word::const_u32(context, bit_length));
        let mut state = self.seeded;
        for block in words.as_chunks::<BLOCK_WORDS>().0 {
            state = sha256_compress(context, state, *block);
        }
        // `Trunc_n`: the first n bytes are the first words.
        let [node @ .., _, _, _, _] = state;
        node
    }

    /// ADRSc of the address the traversal packs (`slh_blake2s::adrs_words`) into `first` (the
    /// layer and the type), `tree_low` and `tree_high` (the tree), `pair` (the key pair and
    /// the chain or height) and `last` (the hash address or tree index): its first five words,
    /// and its last two bytes as a limb, which share their word with the message.
    fn compressed_address<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        [first, tree_low, tree_high, pair, last]: &[Word; ADRS_WORDS],
    ) -> ([Word; ADRSC_WHOLE_WORDS], Limb) {
        let tree_key = [first, tree_low, tree_high].map(|word| word.raw().idx);
        let [layer_and_tree, tree, tree_and_kind] = *self
            .adrsc_tree_words
            .borrow_mut()
            .entry(tree_key)
            .or_insert_with(|| tree_address_words(context, *first, *tree_low, *tree_high));
        // The key pair and the chain or height, the limbs of the pair word, are each a word of
        // ADRSc, big-endian: the limb is the word's high limb. Each of them, and the hash or
        // tree index below, fits a limb by the parameters of SLH-DSA-SHA2-128s (FIPS 205 Table
        // 2): a key pair index is under 2^9, a chain index under 35, a height at most 12 and a
        // FORS index under 14 × 2^12, and the traversal types them as limbs
        // (`TreeAddress::with`). A parameter set with a field of 2^16 or more would need a
        // second limb here.
        let zero = Limb::const_u16(context, 0);
        let key_pair_limb = pair.low(context);
        let key_pair = shifted(context, key_pair_limb, zero);
        let chain_or_height_limb = pair.high(context);
        let chain_or_height = shifted(context, chain_or_height_limb, zero);
        (
            [
                layer_and_tree,
                tree,
                tree_and_kind,
                key_pair,
                chain_or_height,
            ],
            last.low(context),
        )
    }
}

/// The word whose high limb is `high` and low limb `low`: in a big-endian word, `high` is the
/// first two bytes.
fn shifted<Value: IValue>(context: &mut Context<Value>, high: Limb, low: Limb) -> Word {
    Word::from_limbs(context, low, high)
}

/// The three words of ADRSc that hold the layer, the tree and the type: the layer's low byte,
/// the tree's eight bytes big-endian and the type's low byte (FIPS 205 Section 11.2.1: ADRS[3],
/// ADRS[8..16] and ADRS[19]), then the two high bytes of the key pair address (ADRS[20..22]),
/// which are zero since a key pair index is under 2^16. `first` holds the layer in its low limb
/// and the type in its high one, `tree_low` and `tree_high` the tree little-endian, as the
/// traversal packs them.
fn tree_address_words<Value: IValue>(
    context: &mut Context<Value>,
    first: Word,
    tree_low: Word,
    tree_high: Word,
) -> [Word; 3] {
    let [layer, _, kind, _] = word_bytes(context, first);
    let [tree_byte_0, tree_byte_1, tree_byte_2, tree_byte_3] = word_bytes(context, tree_low);
    let [tree_byte_4, tree_byte_5, tree_byte_6, tree_byte_7] = word_bytes(context, tree_high);
    let zero = U8Wrapper::from(0).constant(context);
    [
        Word::from_be_bytes(context, [layer, tree_byte_7, tree_byte_6, tree_byte_5]),
        Word::from_be_bytes(
            context,
            [tree_byte_4, tree_byte_3, tree_byte_2, tree_byte_1],
        ),
        Word::from_be_bytes(context, [tree_byte_0, kind, zero, zero]),
    ]
}

#[cfg(test)]
#[path = "slh_sha2_test.rs"]
mod slh_sha2_test;
