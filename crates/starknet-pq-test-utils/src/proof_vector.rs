//! Fixed public inputs and fake signing keys for the committed four-signature proof.

use starknet_pq_ledger_core::{SignatureScheme, SigningKey, TxHash};

use crate::FakeRng;

/// The proof covers four transaction hashes, independent of how a transaction encodes today,
/// one signed under each scheme in the order SLH-BLAKE2s-128s, SLH-DSA-SHA2-128s,
/// SLH-BLAKE2s-128f, SLH-DSA-SHA2-128f. Keep these inputs shared between the stable verifier
/// and the proof reproduction test. The first two hashes are the first two transaction hashes
/// from generator seed 41 at commit 3badc821; the other two are bytes of the same stream as
/// the keys.
pub fn proof_vector_inputs() -> [(TxHash, SigningKey); 4] {
    let first = TxHash::from([
        0x3b, 0xe9, 0x71, 0xce, 0xa1, 0xc1, 0x09, 0xe8, 0x12, 0xa6, 0xbf, 0x1f, 0xb5, 0xfa, 0x91,
        0xd4, 0x26, 0x00, 0xa7, 0x05, 0xdd, 0x20, 0xae, 0x4c, 0x3f, 0xc9, 0xc5, 0x3e, 0x78, 0x03,
        0x30, 0xdf,
    ]);
    let second = TxHash::from([
        0x67, 0xe3, 0x10, 0xf7, 0xc3, 0x8d, 0xba, 0x4a, 0x8c, 0x0b, 0x24, 0x21, 0x9f, 0x24, 0x3f,
        0xca, 0xf4, 0xc9, 0x8a, 0x19, 0x2b, 0xfe, 0x9b, 0x19, 0x28, 0xef, 0x2d, 0xc1, 0x7e, 0x0d,
        0x98, 0x7b,
    ]);
    // The first two signing seeds start at offsets 0 and 88 of this stream: an SLH-BLAKE2s-128s
    // key, then an SLH-DSA-SHA2-128s one; the 128f keys and their transaction hashes follow.
    let mut stream = FakeRng::from_seed(41);
    let key = |stream: &mut FakeRng, scheme: SignatureScheme| {
        SigningKey::from_seed(scheme, &stream.bytes(scheme.seed_bytes()))
            .expect("the fake stream supplies a full seed")
    };
    let hash_bytes =
        |stream: &mut FakeRng| -> [u8; 32] { stream.bytes(32).try_into().expect("32 bytes") };
    let first_key = key(&mut stream, SignatureScheme::SlhBlake2s128s);
    stream.bytes(5 * 8);
    let second_key = key(&mut stream, SignatureScheme::SlhDsaSha2_128s);
    let third_key = key(&mut stream, SignatureScheme::SlhBlake2s128f);
    let third = TxHash::from(hash_bytes(&mut stream));
    let fourth_key = key(&mut stream, SignatureScheme::SlhDsaSha2_128f);
    let fourth = TxHash::from(hash_bytes(&mut stream));
    [
        (first, first_key),
        (second, second_key),
        (third, third_key),
        (fourth, fourth_key),
    ]
}
