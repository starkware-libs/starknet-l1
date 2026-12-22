use std::collections::HashSet;

use starknet_pq_ledger_core::to_prefixed_hex;

use super::*;

const WORKER_TAG: DomainTag = DomainTag::new("SNPQ/DEVNET-WORKER/v0");

fn secret(byte: u8) -> SeedSource {
    SeedSource::Secret(Zeroizing::new(vec![byte; 48]))
}

#[test]
fn public_seeds_are_unchanged() {
    let block = |counter: u64| {
        LedgerHasher::hash(
            FUNDED_KEY_TAG,
            &[7u64, 3, counter].map(u64::to_be_bytes).concat(),
        )
    };
    let blocks = [block(0).0, block(1).0].concat();
    for scheme in SignatureScheme::ALL {
        let expected = &blocks[..scheme.seed_bytes()];
        assert_eq!(
            *SeedSource::Public.seed(FUNDED_KEY_TAG, 7, 3, scheme),
            expected
        );
        assert_eq!(devnet_seed(FUNDED_KEY_TAG, 7, 3, scheme), expected);
        assert_eq!(funded_seed(7, 3, scheme), expected);
    }
}

#[test]
fn secret_seeds_differ_by_secret_tag_network_index_and_scheme() {
    let mut seeds = vec![SeedSource::Public.seed(FUNDED_KEY_TAG, 7, 3, SignatureScheme::ALL[0])];
    for scheme in SignatureScheme::ALL {
        let seed = secret(1).seed(FUNDED_KEY_TAG, 7, 3, scheme);
        assert_eq!(
            secret(1).seed(FUNDED_KEY_TAG, 7, 3, scheme),
            seed,
            "the same inputs give the same seed"
        );
        seeds.extend([
            seed,
            secret(2).seed(FUNDED_KEY_TAG, 7, 3, scheme),
            secret(1).seed(WORKER_TAG, 7, 3, scheme),
            secret(1).seed(FUNDED_KEY_TAG, 8, 3, scheme),
            secret(1).seed(FUNDED_KEY_TAG, 7, 4, scheme),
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
    let seed = source.seed(FUNDED_KEY_TAG, 7, 3, SignatureScheme::SlhBlake2s128s);
    assert_eq!(
        to_prefixed_hex(&seed),
        "0x90c1d939249869aa4d5ab26372c658a4d229bd5396a705fa9a2d18f797923038\
         8aca683ff783b824a6d3f47e48d2df3e"
    );
}
