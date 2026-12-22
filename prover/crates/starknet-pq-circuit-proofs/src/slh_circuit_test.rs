//! The in-circuit verifier against the native one: it holds for every signature the native signer
//! makes, and fails when the signature, the message or the key changes.

use circuits::context::Context;
use circuits::ivalue::{IValue, qm31_from_u32s};
use circuits::ops::guess;
use starknet_pq_ledger_core::authorization::TX_AUTHORIZATION_CONTEXT;
use starknet_pq_ledger_core::slh_blake2s::Blake2sSlh;
use starknet_pq_ledger_core::slh_dsa::{
    self, FAST_128, N, Node, Params, SMALL_128, SecretKey, keygen_internal, sign_internal,
};
use starknet_pq_ledger_core::{SigningKey, TxHash};
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::{bits, constant_bytes, guess_bytes, guess_words};
use crate::slh_circuit::{
    KeyWords, verify_blake2s_signature, verify_sha2_128s_signature, wots_digits,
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
        let words = guess_words(&mut context, &node_words(&node));
        let digits = wots_digits(&mut context, &words.try_into().expect("four words"));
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
    let public_key = guess_bytes(&mut context, public_key);
    let key = KeyWords::from_bytes(&mut context, &public_key);
    let signature = guess_words(&mut context, signature);
    verify_sha2_128s_signature(&mut context, &key, &signature, &constant_bytes(message));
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
    let public_key = [key.pk_seed, key.pk_root]
        .concat()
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
    let key_bytes = guess_bytes(context, public_key);
    let key = KeyWords::from_bytes(context, &key_bytes);
    let signature = guess_words(context, signature);
    verify_blake2s_signature(context, params, &key, &signature, &constant_bytes(message));
}

fn holds(params: &Params, public_key: &[u8; 32], signature: &[u32], message: &[u8]) -> bool {
    let mut context = Context::<QM31>::default();
    build(&mut context, params, public_key, signature, message);
    context.finalize(false).is_circuit_valid()
}
