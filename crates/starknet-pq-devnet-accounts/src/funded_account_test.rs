use std::collections::HashSet;

use starknet_pq_ledger_core::to_prefixed_hex;

use super::*;

const WORKER_TAG: DomainTag = DomainTag::new("SNPQ/DEVNET-WORKER/v0");

fn secret(byte: u8) -> SeedSource {
    SeedSource::Secret(Zeroizing::new(vec![byte; 48]))
}

#[test]
fn public_seeds_bind_the_chain_and_index() {
    let block = |counter: u64| {
        LedgerHasher::hash(
            FUNDED_KEY_TAG,
            &[
                ChainId::DEVNET.as_bytes().as_slice(),
                &3u64.to_be_bytes(),
                &counter.to_be_bytes(),
            ]
            .concat(),
        )
    };
    let blocks = [block(0).0, block(1).0].concat();
    for scheme in SignatureScheme::ALL {
        let expected = &blocks[..scheme.seed_bytes()];
        assert_eq!(
            *SeedSource::Public.seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, scheme),
            expected
        );
        assert_eq!(
            devnet_seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, scheme),
            expected
        );
        assert_eq!(funded_seed(ChainId::DEVNET, 3, scheme), expected);
    }
}

#[test]
fn the_schemes_take_the_funded_accounts_in_turn() {
    let [first, second, third, fourth] = SignatureScheme::ALL;
    assert_eq!(
        [0, 1, 2, 3, 4, 7].map(funded_account),
        [
            (first, 0),
            (second, 0),
            (third, 0),
            (fourth, 0),
            (first, 1),
            (fourth, 1)
        ]
    );
}

#[test]
fn secret_seeds_differ_by_secret_tag_network_index_and_scheme() {
    let mut seeds =
        vec![SeedSource::Public.seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, SignatureScheme::ALL[0])];
    for scheme in SignatureScheme::ALL {
        let seed = secret(1).seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, scheme);
        assert_eq!(
            secret(1).seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, scheme),
            seed,
            "the same inputs give the same seed"
        );
        seeds.extend([
            seed,
            secret(2).seed(FUNDED_KEY_TAG, ChainId::DEVNET, 3, scheme),
            secret(1).seed(WORKER_TAG, ChainId::DEVNET, 3, scheme),
            secret(1).seed(FUNDED_KEY_TAG, ChainId::TESTNET, 3, scheme),
            secret(1).seed(FUNDED_KEY_TAG, ChainId::DEVNET, 4, scheme),
        ]);
    }
    // Every 16-byte part of a key's seed depends on each input, not only the seed as a whole.
    let parts: Vec<&[u8]> = seeds.iter().flat_map(|seed| seed.chunks(16)).collect();
    let distinct_parts: HashSet<&[u8]> = parts.iter().copied().collect();
    assert_eq!(distinct_parts.len(), parts.len());
}

/// The expected seed was computed apart from this code, with Python's `hashlib.blake2s` on the
/// preimages [`SeedSource::seed`] documents, each hash framed as the ledger hash is: the tag's
/// length in 4 little-endian bytes, the tag, the data. It pins today's derivation: another one would leave
/// the simulator's funded accounts without their keys.
#[test]
fn a_secret_seed_has_its_pinned_value() {
    let source = SeedSource::Secret(Zeroizing::new((0..48).collect()));
    let seed = source.seed(
        FUNDED_KEY_TAG,
        ChainId::DEVNET,
        3,
        SignatureScheme::SlhBlake2s128s,
    );
    assert_eq!(
        to_prefixed_hex(&seed),
        "0x23ce935d849630dae9befd57014785d775918a0c15af353946a0557011cfbc66\
         16df3d43abf1d28c3a5efa28d5f32332"
    );
}
