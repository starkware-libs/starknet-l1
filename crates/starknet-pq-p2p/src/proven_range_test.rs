use proptest::prelude::*;
use starknet_pq_ledger_core::{DecodeError, Digest, Encode, decode_exact};

use crate::hash::BlockHash;
use crate::proven_range::ProvenRange;
use crate::units::Height;
use starknet_pq_authorization_proof::ProofOutput;

fn sample() -> ProvenRange {
    ProvenRange {
        after: BlockHash(Digest([1; 32])),
        last: BlockHash(Digest([2; 32])),
        last_height: Height(0x0102),
        num_txs: 0x0506,
        num_entries: 0x0304,
        digest: ProofOutput([5; 32]),
    }
}

#[test]
fn a_range_is_its_fields_in_order() {
    let encoded = [
        vec![1; 32],
        vec![2; 32],
        0x0102u64.encode(),
        0x0506u64.encode(),
        0x0304u64.encode(),
        vec![5; 32],
    ]
    .concat();
    assert_eq!(encoded.len(), 120);
    assert_eq!(sample().encode(), encoded);
    assert_eq!(decode_exact::<ProvenRange>(&encoded), Ok(sample()));
}

#[test]
fn a_range_truncated_or_extended_is_refused() {
    let encoded = sample().encode();
    for len in [0, 31, 64, 72, 80, 88, 119] {
        assert!(
            matches!(
                decode_exact::<ProvenRange>(&encoded[..len]),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "a prefix of {len} bytes"
        );
    }
    let mut extended = encoded;
    extended.push(5);
    assert_eq!(
        decode_exact::<ProvenRange>(&extended),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

proptest! {
    #[test]
    fn any_range_round_trips(
        after in any::<[u8; 32]>(),
        last in any::<[u8; 32]>(),
        last_height in any::<u64>(),
        num_txs in any::<u64>(),
        num_entries in any::<u64>(),
        digest in any::<[u8; 32]>(),
    ) {
        let range = ProvenRange {
            after: BlockHash(Digest(after)),
            last: BlockHash(Digest(last)),
            last_height: Height(last_height),
            num_txs,
            num_entries,
            digest: ProofOutput(digest),
        };
        prop_assert_eq!(decode_exact::<ProvenRange>(&range.encode()), Ok(range));
    }

    /// Every string of a range's length is the one encoding of the range it decodes to.
    #[test]
    fn any_bytes_of_a_range_s_length_are_its_one_encoding(bytes in any::<[u8; 120]>()) {
        let range = decode_exact::<ProvenRange>(&bytes);
        prop_assert_eq!(range.map(|range| range.encode()), Ok(bytes.to_vec()));
    }
}
