use proptest::prelude::*;
use starknet_pq_ledger_core::{DecodeError, Digest, Encode, decode_exact};

use crate::hash::BlockHash;
use crate::proven_ranges_reply::{
    ListedRanges, ListingError, MAX_PROVEN_RANGES_PER_REPLY, ProvenRangesReply, RangeListing,
};
use starknet_pq_authorization_proof::{MAX_AUTHORIZATION_PROOF_BYTES, ProofBytes};

fn block_hash(byte: u8) -> BlockHash {
    BlockHash(Digest([byte; 32]))
}

fn proof(bytes: &[u8]) -> ProofBytes {
    ProofBytes::new(bytes.to_vec()).expect("under the cap")
}

#[test]
fn a_reply_is_the_last_block_of_each_range_then_the_proof_if_it_has_one() {
    assert_eq!(ProvenRangesReply::Nothing.encode(), vec![0, 0, 0, 0]);
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&[0, 0, 0, 0]),
        Ok(ProvenRangesReply::Nothing)
    );

    let range_ends = vec![block_hash(1), block_hash(2)];
    let listing = RangeListing::new(range_ends.clone(), 255, proof(&[7, 8, 9])).expect("a listing");
    assert_eq!(listing.range_ends(), range_ends);
    assert_eq!(
        (listing.format(), listing.proof()),
        (255, &proof(&[7, 8, 9]))
    );
    let encoded_ranges = [2u32.encode(), vec![1; 32], vec![2; 32]].concat();
    // With the proof: the mark 1, the format, and the proof's bytes with their length.
    let with_proof = [
        encoded_ranges.clone(),
        vec![1, 255],
        3u32.encode(),
        vec![7, 8, 9],
    ]
    .concat();
    let reply = ProvenRangesReply::Ranges(listing);
    assert_eq!(reply.encode(), with_proof);
    assert_eq!(decode_exact::<ProvenRangesReply>(&with_proof), Ok(reply));

    // Without it: the mark 0, and nothing more.
    let listed_ranges = ListedRanges::new(range_ends.clone()).expect("the ranges of a reply");
    assert_eq!(listed_ranges.as_slice(), range_ends);
    let without_proof = [encoded_ranges, vec![0]].concat();
    let reply = ProvenRangesReply::WithoutProof(listed_ranges);
    assert_eq!(reply.encode(), without_proof);
    assert_eq!(decode_exact::<ProvenRangesReply>(&without_proof), Ok(reply));
}

#[test]
fn a_listing_holds_a_range_and_no_more_than_a_reply() {
    assert_eq!(
        RangeListing::new(vec![], 0, proof(&[1])),
        Err(ListingError::NoRanges)
    );
    assert_eq!(ListedRanges::new(vec![]), Err(ListingError::NoRanges));
    let at_the_cap = vec![block_hash(1); MAX_PROVEN_RANGES_PER_REPLY];
    let mut over = at_the_cap.clone();
    over.push(block_hash(1));
    assert_eq!(
        RangeListing::new(at_the_cap.clone(), 0, proof(&[1]))
            .map(|listing| listing.range_ends().len()),
        Ok(MAX_PROVEN_RANGES_PER_REPLY)
    );
    assert_eq!(
        ListedRanges::new(at_the_cap).map(|ranges| ranges.as_slice().len()),
        Ok(MAX_PROVEN_RANGES_PER_REPLY)
    );
    let too_many_ranges = ListingError::TooManyRanges {
        num_ranges: MAX_PROVEN_RANGES_PER_REPLY + 1,
    };
    assert_eq!(
        RangeListing::new(over.clone(), 0, proof(&[1])),
        Err(too_many_ranges)
    );
    assert_eq!(ListedRanges::new(over), Err(too_many_ranges));
}

#[test]
fn counts_over_the_caps_and_an_empty_proof_are_refused_before_their_items_are_read() {
    let over_ranges = u32::try_from(MAX_PROVEN_RANGES_PER_REPLY + 1).unwrap();
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&over_ranges.encode()),
        Err(DecodeError::LengthOverCap {
            type_name: "ProvenRanges.ranges",
            len: u64::from(over_ranges),
            cap: MAX_PROVEN_RANGES_PER_REPLY,
        })
    );
    let range = [1u32.encode(), vec![1; 32], vec![1, 255]].concat();
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&[range.clone(), 0u32.encode()].concat()),
        Err(DecodeError::Empty {
            type_name: "ProvenRanges.proof"
        })
    );
    let over_proof = u32::try_from(MAX_AUTHORIZATION_PROOF_BYTES + 1).unwrap();
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&[range, over_proof.encode()].concat()),
        Err(DecodeError::LengthOverCap {
            type_name: "ProvenRanges.proof",
            len: u64::from(over_proof),
            cap: MAX_AUTHORIZATION_PROOF_BYTES,
        })
    );
}

#[test]
fn a_truncated_or_extended_reply_or_a_mark_that_is_none_is_refused() {
    let reply = ProvenRangesReply::Ranges(
        RangeListing::new(vec![block_hash(1)], 0, proof(&[7])).expect("a listing"),
    );
    let encoded = reply.encode();
    for len in 0..encoded.len() {
        assert!(
            matches!(
                decode_exact::<ProvenRangesReply>(&encoded[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "a prefix of {len} bytes"
        );
    }
    let mut extended = encoded.clone();
    extended.push(0);
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&extended),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    // The mark, after the count and the range's last block: 0 ends the reply, so the format
    // and the proof are bytes after it, and any mark but 0 and 1 is none.
    let mark_at = 4 + 32;
    assert_eq!(encoded[mark_at], 1);
    let mut without_proof = encoded.clone();
    without_proof[mark_at] = 0;
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&without_proof),
        Err(DecodeError::TrailingBytes {
            num_bytes: encoded.len() - mark_at - 1
        })
    );
    let mut other_mark = encoded;
    other_mark[mark_at] = 2;
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&other_mark),
        Err(DecodeError::UnknownTag {
            type_name: "ProvenRanges.proof",
            tag: 2
        })
    );
    // "Nothing" is the count alone: bytes after it are not a reply.
    assert_eq!(
        decode_exact::<ProvenRangesReply>(&[0, 0, 0, 0, 0]),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

proptest! {
    #[test]
    fn any_reply_round_trips(
        range_ends in proptest::collection::vec(any::<[u8; 32]>(), 0..5),
        format in any::<u8>(),
        proof_bytes in proptest::option::of(proptest::collection::vec(any::<u8>(), 1..40)),
    ) {
        let range_ends: Vec<BlockHash> = range_ends
            .into_iter()
            .map(|last| BlockHash(Digest(last)))
            .collect();
        let reply = match proof_bytes {
            Some(proof_bytes) => RangeListing::new(range_ends, format, proof(&proof_bytes))
                .map(ProvenRangesReply::Ranges),
            None => ListedRanges::new(range_ends).map(ProvenRangesReply::WithoutProof),
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                prop_assert_eq!(error, ListingError::NoRanges);
                ProvenRangesReply::Nothing
            }
        };
        prop_assert_eq!(decode_exact::<ProvenRangesReply>(&reply.encode()), Ok(reply));
    }

    /// Every byte string is refused or is the one encoding of the reply it decodes to.
    #[test]
    fn any_bytes_are_refused_or_are_a_reply_s_one_encoding(
        mut bytes in proptest::collection::vec(any::<u8>(), 0..120),
        num_ranges in 0u8..3,
    ) {
        // A small count of ranges, so that some strings do decode.
        if bytes.len() >= 4 {
            bytes[..4].copy_from_slice(&u32::from(num_ranges).to_le_bytes());
        }
        if let Ok(reply) = decode_exact::<ProvenRangesReply>(&bytes) {
            prop_assert_eq!(reply.encode(), bytes);
        }
    }
}
