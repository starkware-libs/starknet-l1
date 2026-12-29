//! The leaf circuit of an authorization proof, one per scheme it verifies ([`LeafScheme`]).
//!
//! For an ordered list of `(tx_hash, key_hash)` entries (design §8.1), its witness is, per entry,
//! the 32-byte transaction hash, the 32-byte key hash, and a public key and signature of the
//! leaf's scheme. It proves that for every entry:
//!
//! 1. the key hash is the key's: H(`ADDRESS_TAG`, scheme tag || key), what an account's
//!    definition holds of a key (`PublicKey::key_hash`), with the leaf's scheme tag a constant
//!    of the preimage, so a key of another scheme never matches;
//! 2. the signature verifies on the transaction hash under the transaction context: on
//!    `0x00 || |context| || context || tx_hash`, pure SLH-DSA with a context (FIPS 205 §10.2),
//!    under the scheme's hash suite.
//!
//! Its single public output is [`authorization_list_hash`] of the entries, computed in the
//! circuit from the same range-checked bytes the checks read, so the entries that are checked
//! are exactly those the verifier hashes.
//!
//! The circuit does not hash transaction bodies: a signature signs the body's hash, which is
//! the transaction hash. The circuit's shape therefore depends only on its scheme and the number
//! of entries.
//!
//! It does not say whose key signed: a transaction is authorized when the keys of its entries
//! are keys of its account's definition, enough of them, which a node checks against its state
//! (design §8.3).
//!
//! [`authorization_list_hash`]: starknet_pq_authorization_proof::authorization_list_hash

use circuits::context::{Context, FinalizedContext};
use circuits::ivalue::{IValue, NoValue};
use circuits::ops::Guess;
use circuits::utils::words_from_le_bytes;
use circuits::wrappers::{U8Wrapper, U32_N_BYTES};
use itertools::chain;
use starknet_pq_ledger_core::authorization::TX_AUTHORIZATION_CONTEXT;
use starknet_pq_ledger_core::domain_tags::{ADDRESS_TAG, AUTHORIZATION_LIST_TAG};
use starknet_pq_ledger_core::slh_dsa::{FAST_128, Params, SMALL_128, pure_message};
use starknet_pq_ledger_core::{DIGEST_BYTES, Encode, SignatureScheme};

use crate::ledger_hash::ledger_hash;
use crate::slh_blake2s::Blake2sHashes;
use crate::slh_circuit::{SlhHashes, verify_signature};
use crate::slh_sha2::Sha2Hashes;
use crate::tx_signature::TxSignature;
use crate::wires::{
    Byte, Endianness, KeyWords, PUBLIC_KEY_BYTES, Word, assert_equal_words, constant_bytes,
};

/// A scheme a leaf verifies: every scheme of the protocol, each with its hash suite, which
/// fixes the order its words read bytes in, and its parameter set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LeafScheme {
    SlhDsaSha2_128s,
    SlhBlake2s128s,
    SlhBlake2s128f,
    SlhDsaSha2_128f,
}

impl LeafScheme {
    /// The leaf scheme that verifies `scheme`'s signatures.
    pub(crate) const fn of(scheme: SignatureScheme) -> Self {
        match scheme {
            SignatureScheme::SlhDsaSha2_128s => Self::SlhDsaSha2_128s,
            SignatureScheme::SlhBlake2s128s => Self::SlhBlake2s128s,
            SignatureScheme::SlhBlake2s128f => Self::SlhBlake2s128f,
            SignatureScheme::SlhDsaSha2_128f => Self::SlhDsaSha2_128f,
        }
    }

    /// The scheme as the protocol names it.
    pub(crate) const fn scheme(self) -> SignatureScheme {
        match self {
            Self::SlhDsaSha2_128s => SignatureScheme::SlhDsaSha2_128s,
            Self::SlhBlake2s128s => SignatureScheme::SlhBlake2s128s,
            Self::SlhBlake2s128f => SignatureScheme::SlhBlake2s128f,
            Self::SlhDsaSha2_128f => SignatureScheme::SlhDsaSha2_128f,
        }
    }

    /// The hash suite the scheme's signatures are verified under.
    const fn suite(self) -> HashSuite {
        match self {
            Self::SlhBlake2s128s | Self::SlhBlake2s128f => HashSuite::Blake2s,
            Self::SlhDsaSha2_128s | Self::SlhDsaSha2_128f => HashSuite::Sha2,
        }
    }

    /// The scheme's FIPS 205 parameter set.
    const fn params(self) -> &'static Params {
        match self {
            Self::SlhDsaSha2_128s | Self::SlhBlake2s128s => &SMALL_128,
            Self::SlhBlake2s128f | Self::SlhDsaSha2_128f => &FAST_128,
        }
    }

    /// The order of the bytes in the scheme's words: its hash suite's.
    const fn endianness(self) -> Endianness {
        match self.suite() {
            HashSuite::Blake2s => Blake2sHashes::ENDIANNESS,
            HashSuite::Sha2 => Sha2Hashes::ENDIANNESS,
        }
    }

    /// Words of one of the scheme's signatures.
    const fn signature_words(self) -> usize {
        self.params().signature_bytes() / U32_N_BYTES
    }
}

/// A hash suite of the circuit: the `SlhHashes` a leaf verifies signatures under.
#[derive(Clone, Copy)]
enum HashSuite {
    Blake2s,
    Sha2,
}

/// One entry's witness: the entry itself, and the key and signature that make it true, the
/// signature as the words of its scheme's order, which the circuit reads it in.
#[derive(Clone)]
pub(crate) struct AuthorizationWitness {
    pub scheme: LeafScheme,
    pub tx_hash: [u8; DIGEST_BYTES],
    pub key_hash: [u8; DIGEST_BYTES],
    pub public_key: [u8; PUBLIC_KEY_BYTES],
    /// `scheme.signature_words()` words.
    pub signature_words: Vec<u32>,
}

impl AuthorizationWitness {
    /// The witness of `signature`.
    pub(crate) fn of(signature: &TxSignature) -> Self {
        let authorization = &signature.authorization;
        let scheme = LeafScheme::of(authorization.scheme());
        // The signature is whole words at every parameter set (`verify_signature`).
        let signature_words = scheme
            .endianness()
            .native_words(authorization.signature().as_bytes());
        Self {
            scheme,
            tx_hash: signature.tx_hash.0.0,
            key_hash: authorization.public_key().key_hash().0.0,
            public_key: authorization
                .public_key()
                .as_bytes()
                .try_into()
                .expect("an SLH public key is two nodes"),
            signature_words,
        }
    }

    /// An all-zero witness of `scheme`: only the shape matters to a verifier.
    fn zero(scheme: LeafScheme) -> Self {
        Self {
            scheme,
            tx_hash: [0; DIGEST_BYTES],
            key_hash: [0; DIGEST_BYTES],
            public_key: [0; PUBLIC_KEY_BYTES],
            signature_words: vec![0; scheme.signature_words()],
        }
    }
}

/// The wires of a witness, guessed in its order: each byte and word range-checked.
pub(crate) struct AuthorizationWires {
    tx_hash: [Byte; DIGEST_BYTES],
    key_hash: [Byte; DIGEST_BYTES],
    public_key: [Byte; PUBLIC_KEY_BYTES],
    signature: Vec<Word>,
}

impl<Value: IValue> Guess<Value> for AuthorizationWitness {
    type Target = AuthorizationWires;

    fn guess(&self, context: &mut Context<Value>) -> AuthorizationWires {
        AuthorizationWires {
            tx_hash: self.tx_hash.map(U8Wrapper::<Value>::from_u8).guess(context),
            key_hash: self
                .key_hash
                .map(U8Wrapper::<Value>::from_u8)
                .guess(context),
            public_key: self
                .public_key
                .map(U8Wrapper::<Value>::from_u8)
                .guess(context),
            signature: self
                .signature_words
                .iter()
                .copied()
                .map(Value::pack_u32)
                .collect::<Vec<_>>()
                .guess(context),
        }
    }
}

/// The leaf circuit of `scheme` for `num_signatures` entries, without values. Its gates and
/// wiring are those of [`build_leaf`] for every list of that length. Not yet padded.
pub(crate) fn leaf_shape(scheme: LeafScheme, num_signatures: usize) -> FinalizedContext<NoValue> {
    build_leaf::<NoValue>(
        scheme,
        &vec![AuthorizationWitness::zero(scheme); num_signatures],
    )
}

/// The leaf circuit of `scheme` for `witnesses`, in list order: with every wire's value when
/// `Value` is `QM31`, what the prover proves. Not yet padded.
///
/// # Panics
///
/// If a witness is of another scheme: a leaf verifies one.
pub(crate) fn build_leaf<Value: IValue>(
    scheme: LeafScheme,
    witnesses: &[AuthorizationWitness],
) -> FinalizedContext<Value> {
    let mut context = Context::<Value>::new();
    let mut list_entries = Vec::new();
    for witness in witnesses {
        assert_eq!(witness.scheme, scheme, "a leaf verifies one scheme");
        let wires = witness.guess(&mut context);
        verify_signature_of_key(&mut context, scheme, &wires);
        list_entries.extend_from_slice(&wires.tx_hash);
        list_entries.extend_from_slice(&wires.key_hash);
    }
    let list_hash = ledger_hash(&mut context, AUTHORIZATION_LIST_TAG, &list_entries);
    context.set_outputs(&list_hash);
    context.finalize(false)
}

/// Constrains the key of `wires`, of `scheme`, to have its key hash, and its signature to verify
/// on its transaction hash under [`TX_AUTHORIZATION_CONTEXT`].
fn verify_signature_of_key<Value: IValue>(
    context: &mut Context<Value>,
    scheme: LeafScheme,
    wires: &AuthorizationWires,
) {
    let scheme_tag = constant_bytes(context, &scheme.scheme().encode());
    let encoded_key: Vec<Byte> = chain!(&scheme_tag, &wires.public_key).copied().collect();
    let hash_of_key = ledger_hash(context, ADDRESS_TAG, &encoded_key);
    let key_hash_words = words_from_le_bytes(context, &wires.key_hash);
    assert_equal_words(context, &hash_of_key.0, &key_hash_words);

    let key = KeyWords::from_bytes(context, &wires.public_key, scheme.endianness());
    // FIPS 205 Section 10.2's framing of a pure signature's message, before the message itself.
    let message_prefix = pure_message(TX_AUTHORIZATION_CONTEXT, &[])
        .expect("the transaction context is under 256 bytes");
    let message_prefix = constant_bytes(context, &message_prefix);
    let message: Vec<Byte> = chain!(&message_prefix, &wires.tx_hash).copied().collect();
    let params = scheme.params();
    match scheme.suite() {
        HashSuite::Blake2s => {
            verify_signature::<_, Blake2sHashes>(context, params, &key, &wires.signature, &message)
        }
        HashSuite::Sha2 => {
            verify_signature::<_, Sha2Hashes>(context, params, &key, &wires.signature, &message);
        }
    }
}

#[cfg(test)]
#[path = "authorization_circuit_test.rs"]
mod authorization_circuit_test;
