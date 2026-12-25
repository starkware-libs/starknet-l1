use crate::hash::TxHash;
use proptest::prelude::*;
use starknet_pq_ledger_core::decode_exact;
use starknet_pq_pow::compact_target::CompactTarget;

use super::test_support::{aux_pow, aux_pow_with_extra_nonce, header, with_aux_pow};
use super::*;
use crate::tx_list_entry::test_support::arb_entry_keys;
use crate::upgrades::Upgrade;
use crate::upgrades::test_support::SECOND_UPGRADE;

#[test]
fn header_encoding_has_fixed_size_and_hash_covers_every_field() {
    let base = header(BlockHash::default(), 0);
    assert_eq!(BlockHeader::ENCODED_BYTES, 160);
    assert_eq!(base.encode().len(), BlockHeader::ENCODED_BYTES);
    assert_eq!(decode_exact::<BlockHeader>(&base.encode()), Ok(base));
    let variants = [
        BlockHeader {
            upgrade_id: SECOND_UPGRADE.id,
            ..base
        },
        BlockHeader {
            gas_used: GasAmount(1),
            ..base
        },
        BlockHeader {
            timestamp: 1,
            ..base
        },
        BlockHeader {
            difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
            ..base
        },
        BlockHeader {
            tx_list_commitment: Digest([1; 32]),
            ..base
        },
        BlockHeader {
            release_commitment: Digest([1; 32]),
            ..base
        },
        BlockHeader {
            parent_hash: BlockHash::from([1; 32]),
            ..base
        },
        BlockHeader {
            height: Height(2),
            ..base
        },
        BlockHeader {
            reward_address: Address::from([1; 32]),
            ..base
        },
    ];
    for variant in variants {
        assert_ne!(variant.hash(), base.hash(), "{variant:?}");
    }
}

#[test]
fn test_header_encoding_and_hash_are_pinned_to_exact_bytes() {
    let block_header = BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash: BlockHash::from([0x11; 32]),
        height: Height(0x3132_3334_3536_3738),
        tx_list_commitment: Digest([0x22; 32]),
        release_commitment: Digest([0x33; 32]),
        gas_used: GasAmount(0x0102_0304_0506_0708),
        reward_address: Address::from([0x44; 32]),
        timestamp: 0x2122_2324_2526_2728,
        difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
    };
    // Fields in order, integers little-endian.
    let mut expected = vec![0xc4, 0x27, 0xae, 0xf6];
    expected.extend([0x11; 32]);
    expected.extend([0x38, 0x37, 0x36, 0x35, 0x34, 0x33, 0x32, 0x31]);
    expected.extend([0x22; 32]);
    expected.extend([0x33; 32]);
    expected.extend([0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01]);
    expected.extend([0x44; 32]);
    expected.extend([0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21]);
    // The compact target as in a Bitcoin header: Bitcoin's genesis block ends its own with
    // these four bytes before the nonce.
    expected.extend([0xff, 0xff, 0x00, 0x1d]);
    assert_eq!(block_header.encode(), expected);
    assert_eq!(
        // From `ledger_hash` in `docs/transaction_vectors.py`, over the bytes above.
        block_header.hash(),
        BlockHash::from([
            0x4a, 0x31, 0x40, 0xff, 0x98, 0x0c, 0xc6, 0x1c, 0x36, 0x1a, 0xd8, 0xae, 0x2a, 0xd5,
            0xaa, 0x79, 0x63, 0xd3, 0xc4, 0x7f, 0xa2, 0xec, 0x49, 0x5e, 0xd9, 0xfd, 0x67, 0xef,
            0x6c, 0xad, 0x27, 0x71
        ])
    );
}

#[test]
fn relayed_block_rejects_more_transactions_than_the_wire_cap() {
    let block_header = header(BlockHash::default(), 0);
    let mut bytes = block_header.encode();
    aux_pow(&block_header).encode_to(&mut bytes);
    (u32::try_from(MAX_TXS_PER_BLOCK_WIRE).unwrap() + 1).encode_to(&mut bytes);
    assert_eq!(
        decode_exact::<RelayedBlock>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "RelayedBlock.tx_list",
            len: u64::try_from(MAX_TXS_PER_BLOCK_WIRE + 1).unwrap(),
            cap: MAX_TXS_PER_BLOCK_WIRE,
        })
    );
}

#[test]
fn the_block_hash_does_not_cover_the_aux_pow() {
    let block_header = header(BlockHash::default(), 0);
    let first = with_aux_pow(block_header);
    let second = HeaderWithAuxPow {
        header: block_header,
        aux_pow: aux_pow_with_extra_nonce(&block_header, 1),
    };
    assert_ne!(first.aux_pow, second.aux_pow);
    assert_eq!(first.hash(), block_header.hash());
    assert_eq!(second.hash(), block_header.hash());
}

#[test]
fn a_header_with_aux_pow_is_the_header_then_the_aux_pow() {
    let block_header = header(BlockHash::from([1; 32]), 4);
    let header_with_aux_pow = with_aux_pow(block_header);
    let mut expected = block_header.encode();
    header_with_aux_pow.aux_pow.encode_to(&mut expected);
    assert_eq!(header_with_aux_pow.encode(), expected);
    assert_eq!(
        decode_exact::<HeaderWithAuxPow>(&expected),
        Ok(header_with_aux_pow.clone())
    );
    assert_eq!(
        HeaderWithAuxPow::MAX_ENCODED_BYTES,
        BlockHeader::ENCODED_BYTES + AuxPow::MAX_ENCODED_BYTES
    );
    // Cut inside the header, and inside the AuxPoW after its coinbase transaction.
    for len in [0, BlockHeader::ENCODED_BYTES - 1, expected.len() - 1] {
        assert!(
            matches!(
                decode_exact::<HeaderWithAuxPow>(&expected[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "cut to {len} bytes"
        );
    }
    // Cut inside the AuxPoW's coinbase transaction, which gives its own length.
    for len in [BlockHeader::ENCODED_BYTES, BlockHeader::ENCODED_BYTES + 1] {
        assert_eq!(
            decode_exact::<HeaderWithAuxPow>(&expected[..len]),
            Err(DecodeError::Invalid {
                type_name: "AuxPow",
                reason: "the bytes end before the coinbase transaction does",
            }),
            "cut to {len} bytes"
        );
    }
}

/// A compact target a header may hold.
fn compact_target() -> impl Strategy<Value = CompactTarget> {
    (9u32..=32, 0x0000_8000u32..=0x007f_ffff).prop_filter_map(
        "not the compact form of a target in range",
        |(size, mantissa)| CompactTarget::from_bits((size << 24) | mantissa).ok(),
    )
}

/// A header's bytes with `bits` as its compact target.
fn header_bytes_with_bits(bits: u32) -> Vec<u8> {
    let mut bytes = header(BlockHash::default(), 0).encode();
    let target_offset = bytes.len() - 4;
    bytes[target_offset..].copy_from_slice(&bits.to_le_bytes());
    bytes
}

#[test]
fn a_header_with_a_target_out_of_range_or_not_canonical_does_not_decode() {
    // The limits themselves decode.
    for bits in [0x207f_ffff_u32, 0x0901_0000, 0x1d00_ffff] {
        let decoded = decode_exact::<BlockHeader>(&header_bytes_with_bits(bits));
        assert_eq!(
            decoded.map(|block_header| block_header.difficulty_target.bits()),
            Ok(bits),
            "{bits:#010x}"
        );
    }
    for (bits, reason) in [
        (0x0000_0000_u32, "zero"),
        (0x1d80_0001, "negative"),
        (0x2300_00ff, "does not fit 256 bits"),
        // The first compact target past the easiest, and the last before the hardest.
        (0x2100_8000, "easier than the easiest target"),
        (0x0900_ffff, "harder than the hardest target"),
        // Bitcoin's genesis target with its mantissa shifted down a byte.
        (0x1e00_00ff, "not the compact form of its target"),
    ] {
        assert_eq!(
            decode_exact::<BlockHeader>(&header_bytes_with_bits(bits)),
            Err(DecodeError::Invalid {
                type_name: "CompactTarget",
                reason,
            }),
            "{bits:#010x}"
        );
    }
}

proptest! {
    #[test]
    fn test_header_round_trips_with_every_field(
        upgrade_id in any::<[u8; 4]>(),
        parent_hash in any::<[u8; 32]>(),
        height in any::<u64>(),
        tx_list_commitment in any::<[u8; 32]>(),
        release_commitment in any::<[u8; 32]>(),
        gas in any::<u64>(),
        reward_address in any::<[u8; 32]>(),
        timestamp in any::<u64>(),
        difficulty_target in compact_target(),
    ) {
        let block_header = BlockHeader {
            upgrade_id: UpgradeId(upgrade_id),
            parent_hash: BlockHash::from(parent_hash),
            height: Height(height),
            tx_list_commitment: Digest(tx_list_commitment),
            release_commitment: Digest(release_commitment),
            gas_used: GasAmount(gas),
            reward_address: Address::from(reward_address),
            timestamp,
            difficulty_target,
        };
        let encoding = block_header.encode();
        prop_assert_eq!(encoding.len(), BlockHeader::ENCODED_BYTES);
        prop_assert_eq!(decode_exact::<BlockHeader>(&encoding), Ok(block_header));
    }

    #[test]
    fn relayed_block_round_trips(
        salt in any::<u64>(),
        gas in any::<u64>(),
        extra_nonce in 0u64..1_000,
        entries in proptest::collection::vec(
            (any::<[u8; 32]>(), arb_entry_keys()),
            0..8,
        ),
    ) {
        let block_header = BlockHeader { gas_used: GasAmount(gas), ..header(BlockHash::default(), salt) };
        let block = RelayedBlock {
            header: block_header,
            aux_pow: Box::new(aux_pow_with_extra_nonce(&block_header, extra_nonce)),
            tx_list: entries
                .into_iter()
                .map(|(tx_hash, keys)| TxListEntry {
                    tx_hash: TxHash::from(tx_hash),
                    keys,
                })
                .collect(),
        };
        prop_assert_eq!(decode_exact::<RelayedBlock>(&block.encode()), Ok(block));
    }
}
