//! The SHA2 hash suite of SLH-DSA-SHA2 in the circuit: FIPS 205 Section 11.2.1, the hashes of
//! category 1 signatures, on SHA-256 with compressed addresses. Tree traversal uses little-endian
//! words; SHA-256 reads big-endian words.

use circuits::context::Context;
use circuits::ivalue::IValue;
use circuits::ops::Constant;
use circuits::utils::words_from_bytes;
use circuits::wrappers::U8Wrapper;
use starknet_pq_ledger_core::slh_blake2s::ADRS_WORDS;
use starknet_pq_ledger_core::slh_dsa::{N, Params};

use crate::sha256::{self, BLOCK_BYTES, DIGEST_BYTES, State};
use crate::slh_circuit::SlhHashes;
use crate::wires::{Byte, KeyWords, NodeWords, Word, constant_bytes, word_bytes};

/// Reuse the chaining state after the public seed and 48 zero bytes.
pub(crate) struct Sha2Hashes {
    seeded: State,
}

impl SlhHashes for Sha2Hashes {
    fn new<Value: IValue>(context: &mut Context<Value>, pk_seed: &NodeWords) -> Self {
        let zero = U8Wrapper::from(0).constant(context);
        let mut block = [zero; BLOCK_BYTES];
        block[..N].copy_from_slice(&little_endian_bytes(context, pk_seed));
        let initial = sha256::initial_state(context);
        let seeded = sha256::compress_block(context, initial, &block);
        Self { seeded }
    }

    /// H_msg uses MGF1 even when the requested output fits in one digest.
    fn h_msg<Value: IValue>(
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
        seed.extend(sha256::hash(context, input));
        let mut output = Vec::new();
        for counter in (0_u32..).take(params.digest_bytes.div_ceil(DIGEST_BYTES)) {
            let mut block = seed.clone();
            block.extend(constant_bytes(context, &counter.to_be_bytes()));
            output.extend(sha256::hash(context, block));
        }
        words_from_bytes(context, &output[..params.digest_bytes])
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
    /// F, H and T use the same hash with different addresses and input lengths.
    fn hash<Value: IValue>(
        &self,
        context: &mut Context<Value>,
        adrs: &[Word; ADRS_WORDS],
        values: &[NodeWords],
    ) -> NodeWords {
        let mut input = compressed_address(context, adrs);
        input.extend(little_endian_bytes(context, values.as_flattened()));
        // The seed block is the first of the message.
        let digest = sha256::finish(context, self.seeded, 1, input);
        words_from_bytes(context, &digest[..N])
            .try_into()
            .expect("one SLH node")
    }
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

/// The bytes of `values`, each word's least significant byte first, bound to their words.
fn little_endian_bytes<Value: IValue>(context: &mut Context<Value>, values: &[Word]) -> Vec<Byte> {
    values
        .iter()
        .flat_map(|&word| word_bytes(context, word))
        .collect()
}
