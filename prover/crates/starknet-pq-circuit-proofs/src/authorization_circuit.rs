//! The leaf circuit of an authorization proof.
//!
//! For an ordered list of `(tx_hash, key_hash)` entries (design §8.1), its witness is, per entry,
//! the 32-byte transaction hash, the 32-byte key hash, and an SLH-BLAKE2s-128s public key and
//! signature. It proves that for every entry:
//!
//! 1. the key hash is the key's: H(`ADDRESS_TAG`, scheme tag || key), what an account's
//!    definition holds of a key (`PublicKey::key_hash`), with the SLH-BLAKE2s-128s tag a constant
//!    of the preimage, so a key of another scheme never matches;
//! 2. the signature verifies on the transaction hash under the transaction context: on
//!    `0x00 || |context| || context || tx_hash`, pure SLH-DSA with a context (FIPS 205 §10.2).
//!
//! Its single public output is [`authorization_list_hash`] of the entries, computed in the
//! circuit from the same range-checked bytes the checks read, so the entries that are checked
//! are exactly those the verifier hashes.
//!
//! The circuit does not hash transaction bodies: a signature signs the body's hash, which is
//! the transaction hash. The circuit's shape therefore depends only on the number of entries.
//!
//! It does not say whose key signed: a transaction is authorized when the keys of its entries
//! are keys of its account's definition, enough of them, which a node checks against its state
//! (design §8.3).
//!
//! [`authorization_list_hash`]: starknet_pq_authorization_proof::authorization_list_hash

use circuits::context::{Context, FinalizedContext};
use circuits::ivalue::{IValue, NoValue};
use circuits::utils::le_u32s_from_bytes;
use circuits::wrappers::U32_N_BYTES;
use starknet_pq_ledger_core::authorization::TX_AUTHORIZATION_CONTEXT;
use starknet_pq_ledger_core::domain_tags::{ADDRESS_TAG, AUTHORIZATION_LIST_TAG};
use starknet_pq_ledger_core::slh_dsa::{N, SMALL_128, pure_message};
use starknet_pq_ledger_core::{DIGEST_BYTES, Encode, SignatureScheme};
use stwo::core::fields::qm31::QM31;

use crate::byte_wires::{
    Byte, assert_equal_words, constant_bytes, guess_bytes, guess_words, words,
};
use crate::ledger_hash::ledger_hash;
use crate::slh_circuit::{KeyWords, verify_blake2s_signature};
use crate::tx_signature::TxSignature;

/// Bytes of an SLH-BLAKE2s-128s public key: PK.seed || PK.root, n bytes each.
const PUBLIC_KEY_BYTES: usize = 2 * N;

/// Bytes of an SLH-BLAKE2s-128s signature.
const SIGNATURE_BYTES: usize = SMALL_128.signature_bytes();

/// Words of an SLH-BLAKE2s-128s signature.
const SIGNATURE_WORDS: usize = SIGNATURE_BYTES / U32_N_BYTES;

/// One entry's witness: the entry itself, and the key and signature that make it true, the
/// signature as the little-endian words the circuit reads it in.
#[derive(Clone)]
pub(crate) struct AuthorizationWitness {
    pub tx_hash: [u8; DIGEST_BYTES],
    pub key_hash: [u8; DIGEST_BYTES],
    pub public_key: [u8; PUBLIC_KEY_BYTES],
    pub signature_words: [u32; SIGNATURE_WORDS],
}

impl AuthorizationWitness {
    /// The witness of `signature`, which must be SLH-BLAKE2s-128s.
    pub(crate) fn of(signature: &TxSignature) -> Self {
        let authorization = &signature.authorization;
        assert_eq!(
            authorization.scheme(),
            SignatureScheme::SlhBlake2s128s,
            "the circuit verifies SLH-BLAKE2s-128s only"
        );
        let signature_bytes: [u8; SIGNATURE_BYTES] = authorization
            .signature()
            .as_bytes()
            .try_into()
            .expect("an SLH-BLAKE2s-128s signature is 7,856 bytes");
        Self {
            tx_hash: signature.tx_hash.0.0,
            key_hash: authorization.public_key().key_hash().0.0,
            public_key: authorization
                .public_key()
                .as_bytes()
                .try_into()
                .expect("an SLH-BLAKE2s-128s key is 32 bytes"),
            signature_words: le_u32s_from_bytes(signature_bytes),
        }
    }

    /// An all-zero witness: only the shape matters to a verifier.
    fn zero() -> Self {
        Self {
            tx_hash: [0; DIGEST_BYTES],
            key_hash: [0; DIGEST_BYTES],
            public_key: [0; PUBLIC_KEY_BYTES],
            signature_words: [0; SIGNATURE_WORDS],
        }
    }
}

/// The leaf circuit for `witnesses`, in list order, with every wire's value: what the prover
/// proves. Not yet padded.
pub(crate) fn leaf_with_witness(witnesses: &[AuthorizationWitness]) -> FinalizedContext<QM31> {
    build::<QM31>(witnesses)
}

/// The leaf circuit for `num_signatures` entries, without values. Its gates and wiring are those of
/// [`leaf_with_witness`] for every list of that length. Not yet padded.
pub(crate) fn leaf_shape(num_signatures: usize) -> FinalizedContext<NoValue> {
    build::<NoValue>(&vec![AuthorizationWitness::zero(); num_signatures])
}

fn build<Value: IValue>(witnesses: &[AuthorizationWitness]) -> FinalizedContext<Value> {
    let mut context = Context::<Value>::new();
    let mut list_entries = Vec::new();
    for witness in witnesses {
        let tx_hash = guess_bytes(&mut context, &witness.tx_hash);
        let key_hash = guess_bytes(&mut context, &witness.key_hash);
        verify_signature_of_key(&mut context, witness, &tx_hash, &key_hash);
        list_entries.extend_from_slice(&tx_hash);
        list_entries.extend_from_slice(&key_hash);
    }
    let list_hash = ledger_hash(&mut context, AUTHORIZATION_LIST_TAG, &list_entries);
    context.set_outputs(&list_hash);
    context.finalize(false)
}

/// Constrains `witness`'s key to have the hash `key_hash`, and its signature to verify on
/// `tx_hash` under [`TX_AUTHORIZATION_CONTEXT`].
fn verify_signature_of_key<Value: IValue>(
    context: &mut Context<Value>,
    witness: &AuthorizationWitness,
    tx_hash: &[Byte],
    key_hash: &[Byte],
) {
    let public_key = guess_bytes(context, &witness.public_key);
    let encoded_key = [
        constant_bytes(&SignatureScheme::SlhBlake2s128s.encode()),
        public_key.clone(),
    ]
    .concat();
    let hash_of_key = ledger_hash(context, ADDRESS_TAG, &encoded_key);
    let key_hash_words = words(context, key_hash);
    assert_equal_words(context, &hash_of_key.0, &key_hash_words);

    let key = KeyWords::from_bytes(context, &public_key);
    let signature = guess_words(context, &witness.signature_words);
    // FIPS 205 Section 10.2's framing of a pure signature's message, before the message itself.
    let message_prefix = pure_message(TX_AUTHORIZATION_CONTEXT, &[])
        .expect("the transaction context is under 256 bytes");
    let message: Vec<Byte> = [constant_bytes(&message_prefix), tx_hash.to_vec()].concat();
    verify_blake2s_signature(context, &SMALL_128, &key, &signature, &message);
}

#[cfg(test)]
#[path = "authorization_circuit_test.rs"]
mod authorization_circuit_test;
