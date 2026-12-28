//! The BLAKE2s hash suite of SLH-BLAKE2s in the circuit, as `starknet_pq_ledger_core::slh_blake2s`
//! instantiates it: every hash the native BLAKE2s gadget over word-aligned inputs, F in one block,
//! the tags' framing constant words.

use circuits::blake::blake2s_u32s;
use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::utils::{le_u32s_from_bytes, words_from_le_bytes};
use circuits::wrappers::U32_N_BYTES;
use itertools::chain;
use starknet_pq_ledger_core::hash::domain_prefix;
use starknet_pq_ledger_core::slh_blake2s::{
    ADRS_WORDS, F_TAG, H_MSG_MGF1_TAG, H_MSG_TAG, H_TAG, T_TAG,
};
use starknet_pq_ledger_core::slh_dsa::Params;
use starknet_pq_ledger_core::{DIGEST_BYTES, DomainTag};

use crate::slh_circuit::SlhHashes;
use crate::wires::{Byte, Endianness, KeyWords, NodeWords, Word};

/// Words of the ledger hash's framing of an 8-byte tag: the tag's length, then the tag.
const TAG_PREFIX_WORDS: usize = 3;

/// The tweakable hash functions F, H and T_l of the BLAKE2s instantiation, with their constant
/// prefixes: the circuit's `Blake2sSlh`, under one PK.seed.
pub(crate) struct Blake2sHashes {
    pk_seed: NodeWords,
    f_prefix: [Word; TAG_PREFIX_WORDS],
    h_prefix: [Word; TAG_PREFIX_WORDS],
    t_prefix: [Word; TAG_PREFIX_WORDS],
}

impl SlhHashes for Blake2sHashes {
    const ENDIANNESS: Endianness = Endianness::LittleEndian;

    fn new<Value: IValue>(context: &mut Context<Value>, pk_seed: &NodeWords) -> Self {
        Self {
            pk_seed: *pk_seed,
            f_prefix: tag_words(context, F_TAG),
            h_prefix: tag_words(context, H_TAG),
            t_prefix: tag_words(context, T_TAG),
        }
    }

    /// `H_msg(R, PK.seed, PK.root, M)` as `Blake2sSlh::h_msg` computes it, in words, with any unused
    /// high bytes of the last word ignored. For 128f, both blocks come from MGF1, including the
    /// first 32 bytes. Its seed contains the initial digest, not the full message.
    fn h_msg<Value: IValue>(
        context: &mut Context<Value>,
        params: &Params,
        randomizer: &NodeWords,
        key: &KeyWords,
        message: &[Byte],
    ) -> Vec<Word> {
        // The tag's framing and the three nodes are whole words, so the message starts on a word.
        let prefix = tag_words(context, H_MSG_TAG);
        let message_words = words_from_le_bytes(context, message);
        let input: Vec<Word> = chain!(
            &prefix,
            randomizer,
            &key.pk_seed,
            &key.pk_root,
            &message_words,
        )
        .copied()
        .collect();
        let num_bytes = (input.len() - message_words.len()) * U32_N_BYTES + message.len();
        let digest = blake2s_u32s(context, input, num_bytes);
        if params.digest_bytes <= DIGEST_BYTES {
            return digest.0.to_vec();
        }

        let prefix = tag_words(context, H_MSG_MGF1_TAG);
        let mut output = Vec::new();
        for counter in (0_u32..).take(params.digest_bytes.div_ceil(DIGEST_BYTES)) {
            // The counter's four big-endian bytes, as BLAKE2s reads a word: little-endian.
            let counter_word = Word::const_u32(context, counter.swap_bytes());
            let block: Vec<Word> = chain!(
                &prefix,
                randomizer,
                &key.pk_seed,
                &digest.0,
                [&counter_word],
            )
            .copied()
            .collect();
            let num_bytes = block.len() * U32_N_BYTES;
            output.extend(blake2s_u32s(context, block, num_bytes).0);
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
        self.hash(context, &self.f_prefix, adrs, std::slice::from_ref(value))
    }

    fn h<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        left: &NodeWords,
        right: &NodeWords,
    ) -> NodeWords {
        self.hash(context, &self.h_prefix, adrs, &[*left, *right])
    }

    fn t<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        self.hash(context, &self.t_prefix, adrs, values)
    }
}

impl Blake2sHashes {
    /// `prefix || PK.seed || ADRS || values`, hashed and cut to n bytes.
    fn hash<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        prefix: &[Word],
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        let message: Vec<Word> = chain!(prefix, &self.pk_seed, adrs, values.iter().flatten())
            .copied()
            .collect();
        let num_bytes = message.len() * U32_N_BYTES;
        let digest = blake2s_u32s(context, message, num_bytes);
        std::array::from_fn(|index| digest.0[index])
    }
}

/// The ledger hash's framing of `tag`, an 8-byte tag, as constant words.
fn tag_words<Value: IValue>(
    context: &mut Context<Value>,
    tag: DomainTag,
) -> [Word; TAG_PREFIX_WORDS] {
    let prefix: [u8; U32_N_BYTES * TAG_PREFIX_WORDS] = domain_prefix(tag)
        .try_into()
        .expect("8-byte tags frame to three words");
    let words: [u32; TAG_PREFIX_WORDS] = le_u32s_from_bytes(prefix);
    words.map(|word| Word::const_u32(context, word))
}

#[cfg(test)]
#[path = "slh_blake2s_test.rs"]
mod slh_blake2s_test;
