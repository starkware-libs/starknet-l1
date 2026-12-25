use super::*;
use crate::authorization_record::{AuthorizationRecord, KeyBits};
use crate::block::test_support::{header, relayed, with_aux_pow};
use crate::proven_ranges_reply::{ListedRange, ListedRanges, RangeListing};
use crate::range_digests_reply::DigestListing;
use crate::transaction::test_support::transaction;
use crate::tx_list_entry::test_support::keys;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_discovery::PeerAddress;
use starknet_pq_ledger_core::{MAX_LOGICAL_KEYS, decode_exact};
use std::net::SocketAddr;

fn sample_handshake() -> Handshake {
    Handshake {
        version: ProtocolVersion::V1,
        chain_id: ChainId::from_static("DEV_7"),
        relay_txs: true,
        head: BlockHash::from([3; 32]),
        work: Work::from(1234),
        nonce: ConnectionNonce(0x0102_0304_0506_0708),
    }
}

#[test]
fn every_message_round_trips() {
    let block = relayed(
        header(BlockHash::from([1; 32]), 5),
        vec![
            TxListEntry {
                tx_hash: TxHash::from([2; 32]),
                keys: keys(&[12], &[]),
            },
            TxListEntry {
                tx_hash: TxHash::from([3; 32]),
                keys: keys(&[13], &[14]),
            },
        ],
    );
    let messages = vec![
        Message::Handshake(sample_handshake()),
        Message::Handshake(Handshake {
            relay_txs: false,
            ..sample_handshake()
        }),
        Message::TxAnnounce(vec![TxHash::from([4; 32]), TxHash::from([5; 32])]),
        Message::GetTxs(vec![TxHash::from([5; 32])]),
        Message::GetTxs(vec![]),
        Message::Txs(TxsReply {
            txs: vec![transaction(1, 0, 5, 2, 10)],
            not_found: vec![TxHash::from([6; 32])],
        }),
        Message::BlockAnnounce(block.clone()),
        Message::GetHeaders(GetHeaders {
            locator: vec![BlockHash::from([7; 32])],
            stop_hash: None,
        }),
        Message::GetHeaders(GetHeaders {
            locator: vec![BlockHash::from([7; 32]), BlockHash::from([8; 32])],
            stop_hash: Some(BlockHash::from([9; 32])),
        }),
        Message::Headers(vec![with_aux_pow(block.header), with_aux_pow(block.header)]),
        Message::Headers(vec![]),
        Message::GetBlockTxHashes(vec![block.hash()]),
        Message::BlockTxHashes(BlockTxHashesReply {
            blocks: vec![BlockTxHashes {
                block_hash: block.hash(),
                tx_list: block.tx_list.clone(),
            }],
            not_found: vec![BlockHash::from([9; 32])],
        }),
        Message::GetBodies(vec![TxHash::from([15; 32]), TxHash::from([16; 32])]),
        Message::GetBodies(vec![]),
        Message::GetListedTxs(vec![
            TxListEntry {
                tx_hash: TxHash::from([17; 32]),
                keys: keys(&[18], &[]),
            },
            TxListEntry {
                tx_hash: TxHash::from([19; 32]),
                keys: keys(&[20], &[21]),
            },
        ]),
        Message::GetListedTxs(vec![]),
        Message::Bodies(BodiesReply {
            bodies: vec![
                transaction(1, 0, 5, 2, 10).body.clone(),
                transaction(2, 3, 1, 1, 7).body.clone(),
            ],
            not_found: vec![TxHash::from([17; 32])],
        }),
        Message::Bodies(BodiesReply::default()),
        Message::GetProvenRanges(BlockHash::from([18; 32])),
        Message::ProvenRanges(ProvenRangesReply::Nothing),
        Message::ProvenRanges(ProvenRangesReply::Ranges(
            RangeListing::new(
                vec![
                    ListedRange {
                        last: BlockHash::from([19; 32]),
                        records: vec![
                            AuthorizationRecord::NotCovered,
                            AuthorizationRecord::Covered {
                                owner_keys: KeyBits::from_bits(0b11).unwrap(),
                                custody_keys: KeyBits::from_bits(0b1).unwrap(),
                            },
                        ],
                    },
                    ListedRange {
                        last: BlockHash::from([20; 32]),
                        records: vec![],
                    },
                ],
                255,
                ProofBytes::new(vec![1, 2, 3]).expect("under the cap"),
            )
            .expect("a listing"),
        )),
        Message::ProvenRanges(ProvenRangesReply::WithoutProof(
            ListedRanges::new(vec![ListedRange {
                last: BlockHash::from([21; 32]),
                records: vec![AuthorizationRecord::NotCovered],
            }])
            .expect("the ranges of a reply"),
        )),
        Message::GetRangeDigests(BlockHash::from([22; 32])),
        Message::RangeDigests(RangeDigestsReply::Nothing),
        Message::Ping(PingNonce(0)),
        Message::Pong(PingNonce(u64::MAX)),
        Message::GetAddr,
        Message::Addr(vec![]),
        Message::Addr(vec![seen_address(1), seen_address(2)]),
        Message::RangeDigests(RangeDigestsReply::Digests(
            DigestListing::new(
                vec![ProofOutput([23; 32]), ProofOutput([24; 32])],
                255,
                ProofBytes::new(vec![4, 5]).expect("under the cap"),
            )
            .expect("a listing"),
        )),
    ];
    let mut kinds_seen = [false; 20];
    for message in messages {
        let encoded = message.encode();
        assert_eq!(
            decode_exact::<Message>(&encoded),
            Ok(message.clone()),
            "{}",
            message.name()
        );
        // The kind is the tag that opens the encoding, and names the message.
        assert_eq!(message.kind(), usize::from(encoded[0]));
        assert_eq!(message.name(), Message::KIND_NAMES[message.kind()]);
        kinds_seen[message.kind()] = true;
    }
    assert_eq!(kinds_seen, [true; 20]);
}

#[test]
fn kinds_are_named_in_tag_order() {
    assert_eq!(
        Message::KIND_NAMES,
        [
            "Handshake",
            "TxAnnounce",
            "GetTxs",
            "Txs",
            "BlockAnnounce",
            "GetHeaders",
            "Headers",
            "GetBlockTxHashes",
            "BlockTxHashes",
            "GetBodies",
            "Bodies",
            "GetProvenRanges",
            "ProvenRanges",
            "GetListedTxs",
            "GetRangeDigests",
            "RangeDigests",
            "Ping",
            "Pong",
            "GetAddr",
            "Addr",
        ]
    );
    assert_eq!(Message::GetBlockTxHashes(vec![]).kind(), 7);
    assert_eq!(Message::GetBodies(vec![]).kind(), 9);
    assert_eq!(Message::Bodies(BodiesReply::default()).kind(), 10);
    assert_eq!(
        Message::GetProvenRanges(BlockHash::from([1; 32])).kind(),
        11
    );
    assert_eq!(Message::ProvenRanges(ProvenRangesReply::Nothing).kind(), 12);
    assert_eq!(Message::GetListedTxs(vec![]).kind(), 13);
    assert_eq!(
        Message::GetRangeDigests(BlockHash::from([1; 32])).kind(),
        14
    );
    assert_eq!(Message::RangeDigests(RangeDigestsReply::Nothing).kind(), 15);
    assert_eq!(Message::Txs(TxsReply::default()).name(), "Txs");
    assert_eq!(Message::Txs(TxsReply::default()).kind(), 3);
}

#[test]
fn unknown_tags_are_rejected() {
    // 20 is the first tag with no message.
    for tag in 20..=25 {
        assert_eq!(
            decode_exact::<Message>(&[tag]),
            Err(DecodeError::UnknownTag {
                type_name: "Message",
                tag
            })
        );
    }
    let mut bytes = vec![Message::GET_HEADERS_TAG];
    encode_list::<BlockHash>(&[], &mut bytes);
    bytes.push(2);
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::UnknownTag {
            type_name: "GetHeaders.stop_hash",
            tag: 2
        })
    );
    let mut bytes = Message::Handshake(sample_handshake()).encode();
    // version (2) + chain ID (32) after the tag.
    bytes[1 + 2 + ChainId::ENCODED_BYTES] = 2;
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::UnknownTag {
            type_name: "Handshake.relay_txs",
            tag: 2
        })
    );
}

#[test]
fn get_addr_is_its_tag_alone() {
    assert_eq!(Message::GetAddr.encode(), [18]);
    assert_eq!(Message::GetAddr.channel(), Channel::Control);
    assert_eq!(
        decode_exact::<Message>(&[18, 0]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn addr_is_its_tag_a_count_and_each_address_with_its_time() {
    let message = Message::Addr(vec![seen_address(1)]);
    assert_eq!(
        message.encode(),
        [
            19, 1, 0, 0, 0, // The tag and the count.
            1, 10, 0, 0, 1, 0x28, 0x23, // An IPv4 address and its port, 9000.
            1, 0, 0, 0, 0, 0, 0, 0, // The time.
        ]
    );
    assert_eq!(message.channel(), Channel::Control);
}

#[test]
fn addr_of_the_most_addresses_decodes_and_one_more_is_rejected() {
    let addresses = vec![seen_address(1); MAX_ADDRESSES_PER_MESSAGE];
    let message = Message::Addr(addresses.clone());
    assert_eq!(decode_exact::<Message>(&message.encode()), Ok(message));

    let mut one_more = addresses;
    one_more.push(seen_address(1));
    assert_eq!(
        decode_exact::<Message>(&Message::Addr(one_more).encode()),
        Err(DecodeError::LengthOverCap {
            type_name: "Addr",
            len: 1_001,
            cap: 1_000
        })
    );
}

#[test]
fn addr_cut_short_within_an_address_is_rejected() {
    let mut bytes = Message::Addr(vec![seen_address(1)]).encode();
    bytes.pop();
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        })
    );
}

#[test]
fn ping_and_pong_are_a_tag_and_the_number_little_endian() {
    let nonce = PingNonce(0x0102_0304_0506_0708);
    assert_eq!(Message::Ping(nonce).encode(), [16, 8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(Message::Pong(nonce).encode(), [17, 8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(Message::Ping(nonce).channel(), Channel::Control);
    assert_eq!(Message::Pong(nonce).channel(), Channel::Control);
    assert_eq!(
        decode_exact::<Message>(&[16, 8, 7, 6, 5, 4, 3, 2]),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        })
    );
    assert_eq!(
        decode_exact::<Message>(&[17, 8, 7, 6, 5, 4, 3, 2, 1, 0]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn the_handshake_flag_is_one_byte_after_the_network() {
    let bytes = Message::Handshake(Handshake {
        relay_txs: true,
        ..sample_handshake()
    })
    .encode();
    assert_eq!(bytes[1 + 2 + ChainId::ENCODED_BYTES], 1);
    assert_eq!(
        bytes.len(),
        1 + 2 + ChainId::ENCODED_BYTES + 1 + 32 + 32 + 8
    );
    // The connection's number ends the message, little-endian.
    assert_eq!(bytes[bytes.len() - 8..], [8, 7, 6, 5, 4, 3, 2, 1]);
}

#[test]
fn a_handshake_with_an_extra_flag_does_not_decode() {
    let bytes = Message::Handshake(sample_handshake()).encode();
    for extra_flag in [0, 1] {
        let mut with_extra_flag = bytes.clone();
        with_extra_flag.insert(1 + 2 + ChainId::ENCODED_BYTES + 1, extra_flag);
        assert_eq!(
            decode_exact::<Message>(&with_extra_flag),
            Err(DecodeError::TrailingBytes { num_bytes: 1 })
        );
    }
}

#[test]
fn empty_input_and_truncated_handshake_fail() {
    assert_eq!(
        decode_exact::<Message>(&[]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
    let bytes = Message::Handshake(sample_handshake()).encode();
    assert!(decode_exact::<Message>(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn list_caps_are_enforced() {
    let cases: [(u8, &'static str, usize); 8] = [
        (
            Message::TX_ANNOUNCE_TAG,
            "TxAnnounce",
            MAX_TX_HASHES_PER_ANNOUNCE,
        ),
        (Message::GET_TXS_TAG, "GetTxs", MAX_TX_HASHES_PER_REQUEST),
        (Message::HEADERS_TAG, "Headers", MAX_HEADERS_PER_MESSAGE),
        (
            Message::GET_HEADERS_TAG,
            "GetHeaders.locator",
            MAX_LOCATOR_HASHES,
        ),
        (
            Message::GET_BLOCK_TX_HASHES_TAG,
            "GetBlockTxHashes",
            MAX_BLOCKS_PER_TX_HASHES_REQUEST,
        ),
        (
            Message::GET_BODIES_TAG,
            "GetBodies",
            MAX_TX_HASHES_PER_REQUEST,
        ),
        (
            Message::GET_LISTED_TXS_TAG,
            "GetListedTxs",
            MAX_TX_HASHES_PER_REQUEST,
        ),
        (
            Message::BODIES_TAG,
            "BodiesReply.bodies",
            MAX_TX_HASHES_PER_REQUEST,
        ),
    ];
    for (tag, what, max) in cases {
        let mut bytes = vec![tag];
        (u32::try_from(max).unwrap() + 1).encode_to(&mut bytes);
        assert_eq!(
            decode_exact::<Message>(&bytes),
            Err(DecodeError::LengthOverCap {
                type_name: what,
                len: u64::try_from(max + 1).unwrap(),
                cap: max,
            })
        );
    }
}

#[test]
fn a_bodies_reply_s_not_found_list_is_capped() {
    // An empty list of bodies, then one hash more than the cap.
    let mut bytes = vec![Message::BODIES_TAG];
    0u32.encode_to(&mut bytes);
    (u32::try_from(MAX_TX_HASHES_PER_REQUEST).unwrap() + 1).encode_to(&mut bytes);
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "BodiesReply.not_found",
            len: u64::try_from(MAX_TX_HASHES_PER_REQUEST + 1).unwrap(),
            cap: MAX_TX_HASHES_PER_REQUEST,
        })
    );
}

#[test]
fn only_payloads_use_the_bulk_channel() {
    assert_eq!(Message::Txs(TxsReply::default()).channel(), Channel::Bulk);
    assert_eq!(
        Message::BlockTxHashes(BlockTxHashesReply::default()).channel(),
        Channel::Bulk
    );
    assert_eq!(
        Message::Bodies(BodiesReply::default()).channel(),
        Channel::Bulk
    );
    assert_eq!(
        Message::ProvenRanges(ProvenRangesReply::Nothing).channel(),
        Channel::Bulk
    );
    assert_eq!(
        Message::RangeDigests(RangeDigestsReply::Nothing).channel(),
        Channel::Bulk
    );
    for message in [
        Message::Handshake(sample_handshake()),
        Message::TxAnnounce(vec![]),
        Message::GetTxs(vec![]),
        Message::Headers(vec![]),
        Message::GetBlockTxHashes(vec![]),
        Message::GetBodies(vec![]),
        Message::GetProvenRanges(BlockHash::from([1; 32])),
        Message::GetListedTxs(vec![]),
        Message::GetRangeDigests(BlockHash::from([1; 32])),
    ] {
        assert_eq!(message.channel(), Channel::Control, "{}", message.name());
    }
}

#[test]
fn the_messages_with_an_aux_pow_fit_a_frame_at_their_largest() {
    assert_eq!(AuxPow::MAX_ENCODED_BYTES, 18_490);
    assert_eq!(MAX_HEADERS_REPLY_BYTES, 1 + 4 + 2_000 * (160 + 18_490));
    assert_eq!(TxListEntry::MAX_ENCODED_BYTES, 628);
    assert_eq!(MAX_BLOCK_ANNOUNCE_BYTES, 1 + 160 + 18_490 + 4 + 8_192 * 628);
    assert_eq!(
        MAX_BLOCK_TX_HASHES_REPLY_BYTES,
        1 + 4 + 8 * (32 + 4 + 8_192 * 628) + 4 + 8 * 32
    );
    assert_eq!(MAX_MESSAGE_BYTES, 67_108_864);
}

#[test]
fn test_block_lists_round_trip_at_both_wire_limits() {
    let all: Vec<_> = (0..u8::try_from(MAX_LOGICAL_KEYS).unwrap()).collect();
    let entry = TxListEntry {
        tx_hash: TxHash::from([2; 32]),
        keys: keys(&all, &all[..6]),
    };
    let blocks = (0..MAX_BLOCKS_PER_TX_HASHES_REQUEST)
        .map(|index| BlockTxHashes {
            block_hash: BlockHash::from([u8::try_from(index).unwrap(); 32]),
            tx_list: vec![entry.clone(); MAX_TXS_PER_BLOCK_WIRE],
        })
        .collect();
    let reply = Message::BlockTxHashes(BlockTxHashesReply {
        blocks,
        not_found: vec![],
    });
    let bytes = reply.encode();
    // Each requested block was found, so there are no missing hashes.
    assert_eq!(
        bytes.len(),
        MAX_BLOCK_TX_HASHES_REPLY_BYTES - MAX_BLOCKS_PER_TX_HASHES_REQUEST * 32
    );
    assert_eq!(decode_exact::<Message>(&bytes), Ok(reply));
}

#[test]
fn test_block_list_limits_are_checked_before_reading_entries() {
    let mut bytes = vec![Message::BLOCK_TX_HASHES_TAG];
    let block_count = u32::try_from(MAX_BLOCKS_PER_TX_HASHES_REQUEST).unwrap() + 1;
    block_count.encode_to(&mut bytes);
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "BlockTxHashesReply.blocks",
            len: u64::from(block_count),
            cap: MAX_BLOCKS_PER_TX_HASHES_REQUEST,
        })
    );
    let mut bytes = BlockHash::from([1; 32]).encode();
    let entry_count = u32::try_from(MAX_TXS_PER_BLOCK_WIRE).unwrap() + 1;
    entry_count.encode_to(&mut bytes);
    assert_eq!(
        decode_exact::<BlockTxHashes>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "BlockTxHashes.tx_list",
            len: u64::from(entry_count),
            cap: MAX_TXS_PER_BLOCK_WIRE,
        })
    );
}

#[test]
fn a_headers_reply_over_the_cap_is_rejected() {
    let mut bytes = vec![Message::HEADERS_TAG];
    (u32::try_from(MAX_HEADERS_PER_MESSAGE).unwrap() + 1).encode_to(&mut bytes);
    assert_eq!(
        decode_exact::<Message>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "Headers",
            len: u64::try_from(MAX_HEADERS_PER_MESSAGE).unwrap() + 1,
            cap: MAX_HEADERS_PER_MESSAGE,
        })
    );
}

#[test]
fn a_headers_reply_cut_inside_an_aux_pow_is_rejected() {
    let encoded =
        Message::Headers(vec![with_aux_pow(header(BlockHash::from([1; 32]), 5))]).encode();
    assert!(matches!(
        decode_exact::<Message>(&encoded[..encoded.len() - 1]),
        Err(DecodeError::UnexpectedEnd { .. })
    ));
}

#[test]
fn a_message_whose_aux_pow_is_not_in_its_one_encoding_is_rejected() {
    let header_with_aux_pow = with_aux_pow(header(BlockHash::from([1; 32]), 5));
    let block = RelayedBlock {
        header: header_with_aux_pow.header,
        aux_pow: Box::new(header_with_aux_pow.aux_pow.clone()),
        tx_list: vec![],
    };
    // The AuxPoW follows the 160-byte header, and its parent block hash its coinbase.
    let hash_offset = |aux_pow_offset: usize| {
        aux_pow_offset + 160 + header_with_aux_pow.aux_pow.coinbase_tx.len()
    };
    for (message, aux_pow_offset) in [
        // The tag and the count of headers come first.
        (Message::Headers(vec![header_with_aux_pow.clone()]), 1 + 4),
        (Message::BlockAnnounce(block), 1),
    ] {
        let encoded = message.encode();
        assert_eq!(decode_exact::<Message>(&encoded), Ok(message));
        // Zeros for the parent block hash, as a pool may hand a proof in.
        let mut zero_hash = encoded.clone();
        let hash_offset = hash_offset(aux_pow_offset);
        zero_hash[hash_offset..hash_offset + 32].fill(0);
        assert_eq!(
            decode_exact::<Message>(&zero_hash),
            Err(DecodeError::Invalid {
                type_name: "AuxPow",
                reason: "the parent block hash is not the hash of the parent header",
            })
        );
        // A coinbase index of 1: the four bytes after the hash and the empty branch.
        let mut not_first = encoded;
        not_first[hash_offset + 32 + 1] = 1;
        assert_eq!(
            decode_exact::<Message>(&not_first),
            Err(DecodeError::Invalid {
                type_name: "AuxPow",
                reason: "the coinbase index is not 0",
            })
        );
    }
}

#[test]
fn a_proven_ranges_request_is_its_tag_and_a_block_hash_and_the_reply_fits_a_frame() {
    let request = Message::GetProvenRanges(BlockHash::from([7; 32])).encode();
    assert_eq!(request.len(), 33);
    assert_eq!(request[0], 11);
    assert!(matches!(
        decode_exact::<Message>(&request[..32]),
        Err(DecodeError::UnexpectedEnd { .. })
    ));
    assert_eq!(
        Message::ProvenRanges(ProvenRangesReply::Nothing).encode(),
        vec![12, 0, 0, 0, 0]
    );
    assert_eq!(
        MAX_PROVEN_RANGES_REPLY_BYTES,
        1 + 4 + 8_192 * 36 + 524_288 * 5 + 1 + 1 + 4 + 2_097_152
    );
}

#[test]
fn a_range_digests_request_is_its_tag_and_a_block_hash_and_the_reply_fits_a_frame() {
    let request = Message::GetRangeDigests(BlockHash::from([7; 32])).encode();
    assert_eq!(request.len(), 33);
    assert_eq!(request[0], 14);
    assert!(matches!(
        decode_exact::<Message>(&request[..32]),
        Err(DecodeError::UnexpectedEnd { .. })
    ));
    assert_eq!(
        Message::RangeDigests(RangeDigestsReply::Nothing).encode(),
        vec![15, 0, 0, 0, 0]
    );
    assert_eq!(
        MAX_RANGE_DIGESTS_REPLY_BYTES,
        1 + 4 + 1_048_576 * 32 + 1 + 4 + 2_097_152
    );
}

/// The address `10.0.0.1:9000`, last seen at `last_seen`.
fn seen_address(last_seen: u64) -> SeenAddress {
    SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], 9000))),
        last_seen,
    }
}
