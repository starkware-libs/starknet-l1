//! The in-circuit verifier against the native one: it holds for every signature the native signer
//! makes, and fails when the signature, the message or the key changes.

use circuits::context::Context;
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::{Guess, guess};
use circuits::utils::le_u32s_from_bytes;
use circuits::wrappers::U8Wrapper;
use itertools::chain;
use starknet_pq_ledger_core::authorization::TX_AUTHORIZATION_CONTEXT;
use starknet_pq_ledger_core::slh_blake2s::Blake2sSlh;
use starknet_pq_ledger_core::slh_dsa::{
    self, FAST_128, N, Node, Params, SMALL_128, SecretKey, SlhHash, keygen_internal, sign_internal,
};
use starknet_pq_ledger_core::{SigningKey, TxHash};
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::byte_wires_test::guessed_bytes;
use crate::byte_wires::{Word, bits, constant_bytes};
use crate::slh_circuit::{
    KeyWords, NODE_WORDS, NodeWords, h_msg, parent_index, verify_blake2s_signature,
    verify_sha2_128s_signature, wots_digits,
};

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
    let authorization = signer.authorize_tx(&tx_hash).unwrap();
    assert!(authorization.is_valid_signature(&tx_hash));
    let mut signature = node_words(authorization.signature().as_bytes());
    let message = slh_dsa::pure_message(TX_AUTHORIZATION_CONTEXT, tx_hash.as_bytes()).unwrap();
    let key = authorization.public_key().as_bytes();
    assert!(sha2_holds(key, &signature, &message));
    *signature.last_mut().unwrap() ^= 1;
    assert!(!sha2_holds(key, &signature, &message));
}

#[test]
fn test_sha2_128s_matches_nist_acvp() {
    let vector = include_str!("../vectors/slh_dsa_sha2_128s.txt");
    let key = vector_bytes(vector, "pk=");
    let message = vector_bytes(vector, "message=");
    let signature = vector_bytes(vector, "signature=");
    assert_eq!(signature.len(), SMALL_128.signature_bytes());
    let signature = node_words(&signature);
    assert!(sha2_holds(&key, &signature, &message));
}

#[test]
fn test_a_changed_signature_fails_the_circuit() {
    let (public_key, signature) = signed(&SMALL_128, MESSAGE);
    // The randomizer, a FORS secret, a FORS path node, a WOTS+ value of the top layer, and the
    // last authentication path node.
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
fn test_circuit_digits_are_the_native_digits() {
    for node in [[0u8; N], [0xff; N], *b"0123456789abcdef"] {
        let mut context = Context::<QM31>::default();
        let words = node_wires(&mut context, &node);
        let digits = wots_digits(&mut context, &words);
        let values: Vec<u32> = digits
            .iter()
            .map(|digit| QM31::unpack_u32(&context.get(digit.value)))
            .collect();
        assert_eq!(values, slh_dsa::wots_digits(&node).to_vec(), "{node:?}");
        assert!(context.finalize(false).is_circuit_valid());
    }
}

#[test]
fn test_a_digit_out_of_its_range_fails_the_circuit() {
    // A checksum is at most 480; one forced past 4,095 has no 12-bit decomposition.
    let mut context = Context::<QM31>::default();
    let value = guess(&mut context, qm31_from_u32s(4_096, 0, 0, 0));
    let _ = bits(&mut context, value, 12);
    assert!(!context.finalize(false).is_circuit_valid());
}

#[test]
fn test_each_parent_index_is_its_child_shifted_right() {
    // A 128s XMSS leaf, then the last leaf of the last FORS tree of 128s and of 128f.
    for (leaf_index, num_bits) in [(0b1_0110_1001, 9), (14 * 4_096 - 1, 12), (33 * 64 - 1, 6)] {
        let mut context = Context::<QM31>::default();
        let leaf = guess(&mut context, qm31_from_u32s(leaf_index, 0, 0, 0));
        let leaf_bits = bits(&mut context, leaf, 16);
        let mut index = leaf;
        for (height, bit) in leaf_bits.iter().take(num_bits).enumerate() {
            index = parent_index(&mut context, index, *bit);
            assert_eq!(
                QM31::unpack_u32(&context.get(index)),
                leaf_index >> (height + 1),
                "leaf {leaf_index}, height {height}"
            );
        }
        assert!(context.finalize(false).is_circuit_valid());
    }
}

#[test]
fn test_one_128s_signature_costs_about_four_thousand_compressions() {
    let (public_key, signature) = signed(&SMALL_128, MESSAGE);
    let mut context = Context::<QM31>::default();
    build(&mut context, &SMALL_128, &public_key, &signature, MESSAGE);
    // 3,689 F, 231 two-block H, 7 ten-block and 1 five-block T, and a two-block H_msg.
    assert_eq!(
        context.stats.blake_updates,
        3_689 + 2 * 231 + 7 * 10 + 5 + 2
    );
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

fn sha2_holds(public_key: &[u8], signature: &[u32], message: &[u8]) -> bool {
    let mut context = Context::<QM31>::default();
    let public_key = guessed_bytes(&mut context, public_key);
    let key = KeyWords::from_bytes(&mut context, &public_key);
    let signature_values: Vec<_> = signature.iter().map(|word| QM31::pack_u32(*word)).collect();
    let signature: Vec<Word> = signature_values.guess(&mut context);
    let message = constant_bytes(&mut context, message);
    verify_sha2_128s_signature(&mut context, &key, &signature, &message);
    context.finalize(false).is_circuit_valid()
}

/// An SLH-BLAKE2s signature of `message`, by a fixed key: the 32-byte public key and the
/// signature as words.
fn signed(params: &Params, message: &[u8]) -> ([u8; 32], Vec<u32>) {
    let (sk_seed, sk_prf, pk_seed): (Node, Node, Node) = ([1; N], [2; N], [3; N]);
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
        .expect("32 bytes");
    (public_key, node_words(&signature))
}

fn node_words(bytes: &[u8]) -> Vec<u32> {
    let (words, tail) = bytes.as_chunks::<4>();
    assert!(tail.is_empty(), "signature must contain whole words");
    words.iter().copied().map(u32::from_le_bytes).collect()
}

fn build<Value: IValue>(
    context: &mut Context<Value>,
    params: &Params,
    public_key: &[u8; 32],
    signature: &[u32],
    message: &[u8],
) {
    let key_bytes = public_key.map(U8Wrapper::<Value>::from_u8).guess(context);
    let key = KeyWords::from_bytes(context, &key_bytes);
    let signature_values: Vec<_> = signature
        .iter()
        .map(|word| Value::pack_u32(*word))
        .collect();
    let signature: Vec<Word> = signature_values.guess(context);
    let message = constant_bytes(context, message);
    verify_blake2s_signature(context, params, &key, &signature, &message);
}

fn holds(params: &Params, public_key: &[u8; 32], signature: &[u32], message: &[u8]) -> bool {
    let mut context = Context::<QM31>::default();
    build(&mut context, params, public_key, signature, message);
    context.finalize(false).is_circuit_valid()
}

#[test]
fn test_h_msg_matches_the_native_h_msg() {
    let (randomizer, pk_seed, pk_root): (Node, Node, Node) = ([4; N], [5; N], [6; N]);
    // Message lengths that end on a word and between words, the empty message included; 128f
    // also takes its digest from MGF1.
    for params in [&SMALL_128, &FAST_128] {
        for num_bytes in [0, 1, 4, 37, 58] {
            let message: Vec<u8> = (0..num_bytes)
                .map(|index| u8::try_from(index * 7 % 256).expect("below 256"))
                .collect();
            let mut context = Context::<QM31>::default();
            let randomizer_words = node_wires(&mut context, &randomizer);
            let key = KeyWords {
                pk_seed: node_wires(&mut context, &pk_seed),
                pk_root: node_wires(&mut context, &pk_root),
            };
            let message_bytes = guessed_bytes(&mut context, &message);
            let digest = h_msg(
                &mut context,
                params,
                &randomizer_words,
                &key,
                &message_bytes,
            );
            let expected = Blake2sSlh::h_msg(
                &randomizer,
                &pk_seed,
                &pk_root,
                &message,
                params.digest_bytes,
            );
            let digest_bytes: Vec<u8> = digest
                .iter()
                .flat_map(|word| context.get(*word.raw()).unpack_u32().to_le_bytes())
                .take(params.digest_bytes)
                .collect();
            assert_eq!(
                digest_bytes,
                expected[..params.digest_bytes],
                "{} bytes at {} digest bytes",
                num_bytes,
                params.digest_bytes
            );
            assert!(
                context.finalize(false).is_circuit_valid(),
                "{num_bytes} bytes"
            );
        }
    }
}

/// `node` as guessed words, little-endian.
fn node_wires(context: &mut Context<QM31>, node: &Node) -> NodeWords {
    let words: [u32; NODE_WORDS] = le_u32s_from_bytes(*node);
    words.map(QM31::pack_u32).guess(context)
}
