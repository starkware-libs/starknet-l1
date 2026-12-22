//! H_msg in the circuit against the native `Blake2sSlh::h_msg`, at both parameter sets.

use circuits::context::Context;
use circuits::ivalue::IValue;
use starknet_pq_ledger_core::slh_blake2s::Blake2sSlh;
use starknet_pq_ledger_core::slh_dsa::{FAST_128, N, Node, SMALL_128, SlhHash};
use stwo::core::fields::qm31::QM31;

use crate::slh_blake2s::Blake2sHashes;
use crate::slh_circuit::SlhHashes;
use crate::wires::KeyWords;
use crate::wires::wires_test::{guessed_bytes, node_wires};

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
            let digest = Blake2sHashes::h_msg(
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
