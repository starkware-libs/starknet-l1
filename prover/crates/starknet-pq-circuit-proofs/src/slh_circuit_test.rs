//! The in-circuit verifier against the native one: it holds for every signature the native signer
//! makes and fails on a changed signature, with fixed and with generated keys, messages and bit
//! flips, and it fails on a changed message or key, with fixed ones. The SHA2 verifier holds for
//! the NIST vector and a native transaction signature at either parameter set, and fails
//! on a changed signature, message or key. The digest split, the WOTS+ digits and the chain-end
//! selection are checked on their own, in both word orders, and the row counts of the 128f and
//! SHA2 verifiers are pinned.

use std::array::from_fn;

use circuit_common::finalize::{ComponentSizes, raw_component_sizes};
use circuits::context::Context;
use circuits::extract_bits::extract_bits;
use circuits::ivalue::{IValue, NoValue};
use circuits::ops::Guess;
use circuits::wrappers::{M31Wrapper, U8Wrapper, U32_N_BITS, U32_N_BYTES};
use itertools::chain;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use starknet_pq_ledger_core::authorization::TX_AUTHORIZATION_CONTEXT;
use starknet_pq_ledger_core::slh_blake2s::Blake2sSlh;
use starknet_pq_ledger_core::slh_dsa::{
    self, FAST_128, LG_W, N, Node, Params, SMALL_128, SecretKey, W, keygen_internal, sign_internal,
};
use starknet_pq_ledger_core::{SigningKey, TxHash};
use stwo::core::fields::m31::M31;
use stwo::core::fields::qm31::QM31;

use crate::slh_blake2s::Blake2sHashes;
use crate::slh_circuit::{
    parent_index, select_chain_end, split_digest, verify_signature, wots_digits,
};
use crate::slh_sha2::Sha2Hashes;
use crate::wires::{
    Bit, Byte, Endianness, KeyWords, Limb, NODE_WORDS, NodeWords, PUBLIC_KEY_BYTES, Word,
    constant_bytes,
};

const ENDIANNESSES: [Endianness; 2] = [Endianness::LittleEndian, Endianness::BigEndian];

const MESSAGE: &[u8] = b"\x00\x03ctxa message the circuit hashes";

#[test]
fn test_a_native_signature_holds_in_the_circuit() {
    let (public_key, signature) = signed(&SMALL_128, MESSAGE);
    assert!(holds(&SMALL_128, &public_key, &signature, MESSAGE));
}

#[test]
fn test_128f_accepts_a_native_signature_and_rejects_a_changed_final_path_node() {
    let (public_key, mut signature) = signed(&FAST_128, MESSAGE);
    assert!(holds(&FAST_128, &public_key, &signature, MESSAGE));
    *signature.last_mut().unwrap() ^= 1;
    assert!(!holds(&FAST_128, &public_key, &signature, MESSAGE));
}

#[test]
fn test_sha2_128s_matches_a_native_transaction_signature_and_rejects_a_changed_path() {
    let signer = SigningKey::slh_dsa_sha2_128s(&[1; 48]);
    let tx_hash = TxHash::from([7; 32]);
    let authorization = signer.authorize_tx(&tx_hash);
    assert!(authorization.is_valid_signature(&tx_hash));
    let mut signature = Endianness::BigEndian.native_words(authorization.signature().as_bytes());
    let message = slh_dsa::pure_message(TX_AUTHORIZATION_CONTEXT, tx_hash.as_bytes()).unwrap();
    let key = authorization.public_key().as_bytes();
    assert!(sha2_holds(&SMALL_128, key, &signature, &message));
    *signature.last_mut().unwrap() ^= 1;
    assert!(!sha2_holds(&SMALL_128, key, &signature, &message));
}

#[test]
fn test_sha2_128f_matches_a_native_transaction_signature_and_rejects_a_changed_path() {
    let signer = SigningKey::slh_dsa_sha2_128f(&[2; 48]);
    let tx_hash = TxHash::from([8; 32]);
    let authorization = signer.authorize_tx(&tx_hash);
    assert!(authorization.is_valid_signature(&tx_hash));
    let mut signature = Endianness::BigEndian.native_words(authorization.signature().as_bytes());
    assert_eq!(signature.len(), FAST_128.signature_bytes() / U32_N_BYTES);
    let message = slh_dsa::pure_message(TX_AUTHORIZATION_CONTEXT, tx_hash.as_bytes()).unwrap();
    let key = authorization.public_key().as_bytes();
    assert!(sha2_holds(&FAST_128, key, &signature, &message));
    *signature.last_mut().unwrap() ^= 1;
    assert!(!sha2_holds(&FAST_128, key, &signature, &message));
}

#[test]
fn test_sha2_128s_matches_nist_acvp() {
    let vector = include_str!("../vectors/slh_dsa_sha2_128s.txt");
    let key = vector_bytes(vector, "pk=");
    let message = vector_bytes(vector, "message=");
    let signature = vector_bytes(vector, "signature=");
    assert_eq!(signature.len(), SMALL_128.signature_bytes());
    let signature = Endianness::BigEndian.native_words(&signature);
    assert!(sha2_holds(&SMALL_128, &key, &signature, &message));
}

#[test]
fn test_sha2_128f_matches_nist_acvp() {
    let vector = include_str!("../vectors/slh_dsa_sha2_128f.txt");
    let key = vector_bytes(vector, "pk=");
    let message = vector_bytes(vector, "message=");
    let signature = vector_bytes(vector, "signature=");
    assert_eq!(signature.len(), FAST_128.signature_bytes());
    let signature = Endianness::BigEndian.native_words(&signature);
    assert!(sha2_holds(&FAST_128, &key, &signature, &message));
}

#[test]
fn test_sha2_128s_rejects_a_changed_message_or_key() {
    let vector = include_str!("../vectors/slh_dsa_sha2_128s.txt");
    let key = vector_bytes(vector, "pk=");
    let message = vector_bytes(vector, "message=");
    let signature = Endianness::BigEndian.native_words(&vector_bytes(vector, "signature="));
    let mut other_message = message.clone();
    other_message[0] ^= 1;
    assert!(!sha2_holds(&SMALL_128, &key, &signature, &other_message));
    let mut other_root = key.clone();
    other_root[N] ^= 1;
    assert!(!sha2_holds(&SMALL_128, &other_root, &signature, &message));
    let mut other_seed = key.clone();
    other_seed[0] ^= 1;
    assert!(!sha2_holds(&SMALL_128, &other_seed, &signature, &message));
}

#[test]
fn test_a_changed_signature_fails_the_circuit() {
    let (public_key, signature) = signed(&SMALL_128, MESSAGE);
    // The randomizer, a FORS secret, a FORS path node, a WOTS+ value of layer 1 (word 1,000 is
    // node 250, the 68th of the hypertree's 308), and the last authentication path node.
    for word_index in [0, 4, 100, 1_000, signature.len() - 1] {
        let mut changed = signature.clone();
        changed[word_index] ^= 1;
        assert!(
            !holds(&SMALL_128, &public_key, &changed, MESSAGE),
            "word {word_index} changed"
        );
    }
}

#[test]
fn test_another_message_or_key_fails_the_circuit() {
    let (public_key, signature) = signed(&SMALL_128, MESSAGE);
    let mut other_message = MESSAGE.to_vec();
    other_message[5] ^= 1;
    assert!(!holds(&SMALL_128, &public_key, &signature, &other_message));
    let mut other_root = public_key;
    other_root[N] ^= 1;
    assert!(!holds(&SMALL_128, &other_root, &signature, MESSAGE));
    let mut other_seed = public_key;
    other_seed[0] ^= 1;
    assert!(!holds(&SMALL_128, &other_seed, &signature, MESSAGE));
}

#[test]
fn test_each_parent_index_is_its_child_shifted_right() {
    // A 128s XMSS leaf, then the last leaf of the last FORS tree of 128s and of 128f.
    for (leaf_index, num_bits) in [(0b1_0110_1001, 9), (14 * 4_096 - 1, 12), (33 * 64 - 1, 6)] {
        let mut context = Context::<QM31>::default();
        let leaf = M31Wrapper::from_m31(leaf_index.into()).guess(&mut context);
        let leaf_bits = extract_bits(&mut context, &leaf, 16);
        let mut index = Limb::new_unsafe(*leaf.raw());
        for (height, bit) in leaf_bits.iter().take(num_bits).enumerate() {
            index = parent_index(&mut context, index, *bit);
            assert_eq!(
                QM31::unpack_u32(&context.get(*index.raw())),
                leaf_index >> (height + 1),
                "leaf {leaf_index}, height {height}"
            );
        }
        assert!(context.finalize(false).is_circuit_valid());
    }
}

#[test]
fn test_circuit_digits_at_the_checksum_extremes_are_the_native_digits() {
    // Every digit 0 makes the largest checksum, 480, and every digit 15 makes 0.
    for node in [[0; N], [0xff; N]] {
        assert_circuit_digits_are_native(&node);
    }
}

proptest! {
    #[test]
    fn test_circuit_digits_are_the_native_digits_of_generated_nodes(node in any::<Node>()) {
        assert_circuit_digits_are_native(&node);
    }

    #[test]
    fn test_split_digest_matches_the_native_split_on_generated_digests(
        digest_128s in vec(any::<u8>(), SMALL_128.digest_bytes),
        digest_128f in vec(any::<u8>(), FAST_128.digest_bytes),
        spare_bytes in any::<[u8; U32_N_BYTES]>(),
    ) {
        let digests = [(&SMALL_128, &digest_128s), (&FAST_128, &digest_128f)];
        for ((params, digest), endianness) in digests
            .into_iter()
            .flat_map(|digest| ENDIANNESSES.map(|endianness| (digest, endianness)))
        {
            let mut context = Context::<QM31>::default();
            // The digest as words, the last word's spare bytes random, as H_msg leaves hash bytes
            // there: the split must not read them.
            let num_spare_bytes = digest.len().next_multiple_of(U32_N_BYTES) - digest.len();
            let padded: Vec<u8> = chain!(digest, &spare_bytes[..num_spare_bytes]).copied().collect();
            let words: Vec<_> =
                endianness.native_words(&padded).into_iter().map(QM31::pack_u32).collect();
            let words: Vec<Word> = words.guess(&mut context);
            let split = split_digest(&mut context, params, &words, endianness);
            let (md, tree, leaf) = slh_dsa::split_digest(params, digest);
            let fors_indices: Vec<u64> = split
                .fors_indices
                .iter()
                .map(|bits| bits_value(&context, bits))
                .collect();
            let native_indices: Vec<u64> = slh_dsa::fors_indices(params, md)
                .into_iter()
                .map(u64::from)
                .collect();
            prop_assert_eq!(fors_indices, native_indices, "{:?}", endianness);
            prop_assert_eq!(bits_value(&context, &split.tree_bits), tree, "{:?}", endianness);
            let leaf_value = bits_value(&context, &split.leaf_bits);
            prop_assert_eq!(leaf_value, u64::from(leaf), "{:?}", endianness);
            prop_assert!(context.finalize(false).is_circuit_valid(), "{:?}", endianness);
        }
    }
}

proptest! {
    // Each case signs and verifies at both parameter sets, about a second of work.
    #![proptest_config(ProptestConfig::with_cases(3))]
    #[test]
    fn test_the_circuit_agrees_with_native_verification_on_generated_signatures(
        seeds in any::<[[u8; N]; 3]>(),
        message in vec(any::<u8>(), 0..64),
        changed_word in any::<Index>(),
        changed_bit in 0..U32_N_BITS,
    ) {
        for params in [&SMALL_128, &FAST_128] {
            let (public_key, signature) = signed_with_seeds(params, seeds, &message);
            prop_assert!(holds(params, &public_key, &signature, &message));
            let mut changed = signature.clone();
            let changed_index = changed_word.index(changed.len());
            changed[changed_index] ^= 1 << changed_bit;
            prop_assert!(!natively_holds(params, &public_key, &changed, &message));
            prop_assert!(!holds(params, &public_key, &changed, &message));
        }
    }
}

#[test]
fn test_the_chain_end_is_the_value_after_w_minus_1_minus_digit_steps() {
    let num_digit_bits = u32::try_from(LG_W).expect("lg_w is 4");
    for digit in 0..W {
        let mut context = Context::<QM31>::default();
        // Every word of every value distinct: value `step`, word `index` holds 16 · step + index.
        let mut values: Vec<NodeWords> = Vec::with_capacity(W);
        for step in 0..W {
            let words: [u32; NODE_WORDS] =
                from_fn(|index| u32::try_from(16 * step + index).expect("below 256"));
            values.push(words.map(QM31::pack_u32).guess(&mut context));
        }
        let digit_value = u32::try_from(digit).expect("below 16");
        let digit_wire = M31Wrapper::from_m31(M31::from(digit_value)).guess(&mut context);
        let digit_bits: [Bit; LG_W] = extract_bits(&mut context, &digit_wire, num_digit_bits)
            .try_into()
            .unwrap_or_else(|_| panic!("lg_w bits"));
        let end = select_chain_end(&mut context, &digit_bits, &values);
        let expected_step = W - 1 - digit;
        for (index, word) in end.iter().enumerate() {
            assert_eq!(
                QM31::unpack_u32(&context.get(*word.raw())),
                u32::try_from(16 * expected_step + index).expect("below 256"),
                "digit {digit}, word {index}"
            );
        }
        assert!(context.finalize(false).is_circuit_valid(), "digit {digit}");
    }
}

#[test]
fn test_the_blake2s_128f_verifier_takes_these_rows() {
    // The leaf's pins cover BLAKE2s-128s; this and the SHA2 test below catch a constraint dropped
    // from the other two verifiers.
    let mut context = Context::<NoValue>::default();
    let signature = vec![0; FAST_128.signature_bytes() / U32_N_BYTES];
    build(
        &mut context,
        &FAST_128,
        &[0; PUBLIC_KEY_BYTES],
        &signature,
        MESSAGE,
    );
    assert_eq!(
        raw_component_sizes(&context.finalize(false)),
        ComponentSizes {
            eq: 3_404,
            qm31_ops: 197_748,
            m31_to_u32: 8_608,
            triple_xor: 98_768,
            blake_g_gate: 987_680,
            u32_add: 0,
            sha256_schedule: 0,
            sha256_rounds: 0,
        }
    );
}

#[test]
fn test_sha2_128s_verifier_takes_these_rows() {
    let mut context = Context::<NoValue>::default();
    let signature = vec![0; SMALL_128.signature_bytes() / U32_N_BYTES];
    build_sha2(
        &mut context,
        &SMALL_128,
        &[0; PUBLIC_KEY_BYTES],
        &signature,
        MESSAGE,
    );
    assert_eq!(
        raw_component_sizes(&context.finalize(false)),
        // 3,999 compressions: 16 rounds, 6 schedule and 8 add rows each. The `qm31_ops` rows are
        // the limb shifts of the messages and the traversal's own arithmetic.
        ComponentSizes {
            eq: 1_459,
            qm31_ops: 188_557,
            m31_to_u32: 4_240,
            triple_xor: 0,
            blake_g_gate: 0,
            u32_add: 31_992,
            sha256_schedule: 23_994,
            sha256_rounds: 63_984,
        }
    );
}

#[test]
fn test_sha2_128f_verifier_takes_these_rows() {
    let mut context = Context::<NoValue>::default();
    let signature = vec![0; FAST_128.signature_bytes() / U32_N_BYTES];
    build_sha2(
        &mut context,
        &FAST_128,
        &[0; PUBLIC_KEY_BYTES],
        &signature,
        MESSAGE,
    );
    assert_eq!(
        raw_component_sizes(&context.finalize(false)),
        ComponentSizes {
            eq: 3_936,
            qm31_ops: 552_858,
            m31_to_u32: 9_408,
            triple_xor: 0,
            blake_g_gate: 0,
            u32_add: 96_664,
            sha256_schedule: 72_498,
            sha256_rounds: 193_328,
        }
    );
}

/// Checks the circuit's WOTS+ digits of `node`, in either word order, against the native ones,
/// and that the circuit holds.
fn assert_circuit_digits_are_native(node: &Node) {
    for endianness in ENDIANNESSES {
        let mut context = Context::<QM31>::default();
        let words: NodeWords = endianness
            .native_words(node)
            .into_iter()
            .map(QM31::pack_u32)
            .collect::<Vec<_>>()
            .guess(&mut context)
            .try_into()
            .expect("a node's words");
        let digits = wots_digits(&mut context, &words, endianness);
        let values: Vec<u32> = digits
            .iter()
            .map(|digit| QM31::unpack_u32(&context.get(*digit.value.raw())))
            .collect();
        assert_eq!(
            values,
            slh_dsa::wots_digits(node).to_vec(),
            "{node:?} {endianness:?}"
        );
        assert!(
            context.finalize(false).is_circuit_valid(),
            "{node:?} {endianness:?}"
        );
    }
}

/// The value of `bits`, least significant first.
fn bits_value(context: &Context<QM31>, bits: &[Bit]) -> u64 {
    bits.iter()
        .enumerate()
        .map(|(position, bit)| u64::from(QM31::unpack_u32(&context.get(*bit.raw()))) << position)
        .sum()
}

fn vector_bytes(vector: &str, field: &str) -> Vec<u8> {
    let hex = vector
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .unwrap();
    assert_eq!(hex.len() % 2, 0);
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn sha2_holds(params: &Params, public_key: &[u8], signature: &[u32], message: &[u8]) -> bool {
    let public_key: [u8; PUBLIC_KEY_BYTES] = public_key.try_into().expect("a whole public key");
    let mut context = Context::<QM31>::default();
    build_sha2(&mut context, params, &public_key, signature, message);
    context.finalize(false).is_circuit_valid()
}

fn build_sha2<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    public_key: &[u8; PUBLIC_KEY_BYTES],
    signature: &[u32],
    message: &[u8],
) {
    let (key, signature, message) = guessed_inputs(
        context,
        public_key,
        signature,
        message,
        Endianness::BigEndian,
    );
    verify_signature::<_, Sha2Hashes>(context, params, &key, &signature, &message);
}

/// An SLH-BLAKE2s signature of `message`, by a fixed key: the 32-byte public key and the
/// signature as words.
fn signed(params: &Params, message: &[u8]) -> ([u8; PUBLIC_KEY_BYTES], Vec<u32>) {
    signed_with_seeds(params, [[1; N], [2; N], [3; N]], message)
}

/// A key from `seeds` (SK.seed, SK.prf, PK.seed) and its signature of `message`, which the native
/// verifier accepts.
fn signed_with_seeds(
    params: &Params,
    seeds: [Node; 3],
    message: &[u8],
) -> ([u8; PUBLIC_KEY_BYTES], Vec<u32>) {
    let [sk_seed, sk_prf, pk_seed] = seeds;
    let key = SecretKey {
        sk_seed,
        sk_prf,
        pk_seed,
        pk_root: keygen_internal::<Blake2sSlh>(params, &sk_seed, &pk_seed),
    };
    let signature = sign_internal::<Blake2sSlh>(params, message, &key, &key.pk_seed);
    assert!(slh_dsa::verify_internal::<Blake2sSlh>(
        params,
        message,
        &signature,
        &key.pk_seed,
        &key.pk_root
    ));
    let public_key = chain!(key.pk_seed, key.pk_root)
        .collect::<Vec<u8>>()
        .try_into()
        .expect("a whole public key");
    (
        public_key,
        Endianness::LittleEndian.native_words(&signature),
    )
}

/// Whether the native verifier accepts `signature`, as words, under `public_key`.
fn natively_holds(
    params: &Params,
    public_key: &[u8; PUBLIC_KEY_BYTES],
    signature: &[u32],
    message: &[u8],
) -> bool {
    let signature_bytes: Vec<u8> = signature
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect();
    let (pk_seed, pk_root) = public_key.split_at(N);
    slh_dsa::verify_internal::<Blake2sSlh>(
        params,
        message,
        &signature_bytes,
        pk_seed.try_into().expect("n bytes"),
        pk_root.try_into().expect("n bytes"),
    )
}

fn build<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    public_key: &[u8; PUBLIC_KEY_BYTES],
    signature: &[u32],
    message: &[u8],
) {
    let (key, signature, message) = guessed_inputs(
        context,
        public_key,
        signature,
        message,
        Endianness::LittleEndian,
    );
    verify_signature::<_, Blake2sHashes>(context, params, &key, &signature, &message);
}

/// The verifier's inputs: the key and the signature guessed, the message constant, the key's
/// words in `endianness` (the signature's words are given).
fn guessed_inputs<Value: IValue>(
    context: &mut Context<Value>,
    public_key: &[u8; PUBLIC_KEY_BYTES],
    signature: &[u32],
    message: &[u8],
    endianness: Endianness,
) -> (KeyWords, Vec<Word>, Vec<Byte>) {
    let key_bytes = public_key.map(U8Wrapper::<Value>::from_u8).guess(context);
    let key = KeyWords::from_bytes(context, &key_bytes, endianness);
    let signature_values: Vec<_> = signature
        .iter()
        .map(|word| Value::pack_u32(*word))
        .collect();
    let signature = signature_values.guess(context);
    let message = constant_bytes(context, message);
    (key, signature, message)
}

fn holds(
    params: &Params,
    public_key: &[u8; PUBLIC_KEY_BYTES],
    signature: &[u32],
    message: &[u8],
) -> bool {
    let mut context = Context::<QM31>::default();
    build(&mut context, params, public_key, signature, message);
    context.finalize(false).is_circuit_valid()
}
