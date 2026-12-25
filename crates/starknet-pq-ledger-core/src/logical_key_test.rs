use super::*;
use crate::decode_exact;

const SHA: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;
const BLAKE: SignatureScheme = SignatureScheme::SlhBlake2s128s;

#[test]
fn test_encoding_preserves_priority_and_has_one_count_and_one_tag_per_key() {
    let first = slot(SHA, 7);
    let second = slot(BLAKE, 9);
    let single = LogicalKey::new(first.clone(), None).unwrap();
    let pair = LogicalKey::new(first, Some(second)).unwrap();
    let single_bytes = [&[1, 4][..], &[7; 32]].concat();
    let pair_bytes = [&[2, 4][..], &[7; 32], &[2], &[9; 32]].concat();
    for (key, bytes) in [(single, single_bytes), (pair, pair_bytes)] {
        assert_eq!(key.encode(), bytes);
        assert_eq!(decode_exact::<LogicalKey>(&bytes), Ok(key));
        let mut with_trailing_byte = bytes.clone();
        with_trailing_byte.push(0);
        assert_eq!(
            decode_exact::<LogicalKey>(&with_trailing_byte),
            Err(DecodeError::TrailingBytes { num_bytes: 1 })
        );
        let end = bytes.len() - 1;
        assert_eq!(
            decode_exact::<LogicalKey>(&bytes[..end]),
            Err(DecodeError::UnexpectedEnd {
                needed: 32,
                remaining: 31
            })
        );
    }
}

#[test]
fn test_one_slot_per_hash_even_across_parameter_sets() {
    for family in [
        [SHA, SignatureScheme::SlhDsaSha2_128s],
        [BLAKE, SignatureScheme::SlhBlake2s128f],
    ] {
        for scheme in family {
            let first = slot(family[0], 7);
            let second = slot(scheme, 9);
            let bytes = [vec![2], first.encode(), second.encode()].concat();
            assert_eq!(LogicalKey::new(first, Some(second)), Err(RepeatedHash));
            assert_eq!(
                decode_exact::<LogicalKey>(&bytes),
                Err(DecodeError::Invalid {
                    type_name: "LogicalKey",
                    reason: REPEATED_HASH_REASON,
                })
            );
        }
    }
}

#[test]
fn test_slot_count_is_checked_before_reading_keys() {
    assert_eq!(
        decode_exact::<LogicalKey>(&[0]),
        Err(DecodeError::Empty {
            type_name: "LogicalKey"
        })
    );
    assert_eq!(
        decode_exact::<LogicalKey>(&[3]),
        Err(DecodeError::LengthOverCap {
            type_name: "LogicalKey",
            len: 3,
            cap: 2
        })
    );
}

#[test]
fn test_selection_takes_the_first_safe_slot_and_the_first_if_none_is_safe() {
    let first = slot(SHA, 7);
    let second = slot(BLAKE, 9);
    let key = LogicalKey::new(first.clone(), Some(second.clone())).unwrap();
    assert_eq!(key.select(&[]), &first);
    assert_eq!(key.select(&[BLAKE]), &first);
    assert_eq!(key.select(&[SHA]), &second);
    assert_eq!(key.select(&[SHA, BLAKE]), &first);
}

fn slot(scheme: SignatureScheme, byte: u8) -> PublicKey {
    PublicKey::new(scheme, &[byte; 32]).unwrap()
}
