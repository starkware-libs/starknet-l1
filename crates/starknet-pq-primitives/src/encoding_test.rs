use crate::encoding::{
    BoundedBytes, BoundedVec, DecodeError, Encode, OverCapError, Reader, decode_exact, decode_list,
    decode_option, decode_option_with, encode_list, encode_option, encode_option_with,
};
use crate::hash::{DIGEST_BYTES, Digest};

#[test]
fn test_reader_reports_short_input() {
    let mut reader = Reader::new(&[1, 2, 3]);
    assert_eq!(
        reader.read_u32(),
        Err(DecodeError::UnexpectedEnd {
            needed: 4,
            remaining: 3
        })
    );
}

#[test]
fn test_reader_shows_its_unread_bytes_without_reading_them() {
    let mut reader = Reader::new(&[1, 2, 3, 4]);
    assert_eq!(reader.peek_remaining(), &[1, 2, 3, 4]);
    assert_eq!(reader.remaining_len(), 4);
    assert_eq!(reader.take(3), Ok(&[1, 2, 3][..]));
    assert_eq!(reader.peek_remaining(), &[4]);
    assert_eq!(reader.read_u8(), Ok(4));
    assert_eq!(reader.peek_remaining(), &[] as &[u8]);
}

#[test]
fn test_reader_reads_a_flag_as_zero_or_one_and_nothing_else() {
    let mut reader = Reader::new(&[0, 1, 2, u8::MAX]);
    assert_eq!(reader.read_bool("a flag"), Ok(false));
    assert_eq!(reader.read_bool("a flag"), Ok(true));
    for tag in [2, u8::MAX] {
        assert_eq!(
            reader.read_bool("a flag"),
            Err(DecodeError::UnknownTag {
                type_name: "a flag",
                tag
            })
        );
    }
    assert_eq!(
        reader.read_bool("a flag"),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
}

#[test]
fn test_reader_reads_little_endian_u64() {
    let mut reader = Reader::new(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
    assert_eq!(reader.read_u64(), Ok(0x0807_0605_0403_0201));
    assert_eq!(
        reader.read_u64(),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 1
        })
    );
}

#[test]
fn test_length_over_cap_is_rejected_before_reading_the_items() {
    // Only the length prefix is present; the cap check must fire before any item is read.
    let bytes = 5u32.to_le_bytes();
    assert_eq!(
        decode_exact::<BoundedBytes<4>>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "BoundedBytes",
            len: 5,
            cap: 4
        })
    );
}

#[test]
fn test_bounded_bytes_round_trip_and_layout() {
    let value = BoundedBytes::<4>::new(vec![0xaa, 0xbb]).expect("within cap");
    assert_eq!(value.encode(), vec![2, 0, 0, 0, 0xaa, 0xbb]);
    assert_eq!(decode_exact::<BoundedBytes<4>>(&value.encode()), Ok(value));
}

#[test]
fn test_bounded_constructors_enforce_caps() {
    assert_eq!(
        BoundedBytes::<2>::new(vec![0; 3]),
        Err(OverCapError { len: 3, cap: 2 })
    );
    assert_eq!(
        BoundedVec::<u8, 1>::new(vec![1, 2]),
        Err(OverCapError { len: 2, cap: 1 })
    );
}

#[test]
fn test_trailing_bytes_are_rejected() {
    let mut bytes = Digest([7; DIGEST_BYTES]).encode();
    bytes.push(0);
    assert_eq!(
        decode_exact::<Digest>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn test_integers_are_little_endian_fixed_width() {
    assert_eq!(0x0102u16.encode(), vec![0x02, 0x01]);
    assert_eq!(0x0102_0304u32.encode(), vec![0x04, 0x03, 0x02, 0x01]);
    assert_eq!(7u64.encode(), 7u64.to_le_bytes().to_vec());
    assert_eq!(decode_exact::<u16>(&[0x02, 0x01]), Ok(0x0102));
    assert_eq!(decode_exact::<u128>(&9u128.encode()), Ok(9));
    assert_eq!(decode_exact::<u8>(&[5]), Ok(5));
}

#[test]
fn test_list_round_trips_and_its_cap_is_checked_before_reading_items() {
    let items = vec![1u64, 2, 3];
    let mut bytes = Vec::new();
    encode_list(&items, &mut bytes);
    assert_eq!(&bytes[..4], &3u32.to_le_bytes());
    let mut reader = Reader::new(&bytes);
    assert_eq!(decode_list::<u64>(&mut reader, "items", 3), Ok(items));
    assert_eq!(reader.remaining_len(), 0);
    // Over the cap: reported before any item is read, even though no item follows.
    let mut reader = Reader::new(&bytes[..4]);
    assert_eq!(
        decode_list::<u64>(&mut reader, "items", 2),
        Err(DecodeError::LengthOverCap {
            type_name: "items",
            len: 3,
            cap: 2
        })
    );
    // A huge count with no items: an unexpected end, not an allocation.
    let huge = u32::MAX.to_le_bytes();
    let mut reader = Reader::new(&huge);
    assert!(matches!(
        decode_list::<u64>(&mut reader, "items", usize::MAX),
        Err(DecodeError::UnexpectedEnd { .. })
    ));
}

#[test]
fn test_an_optional_field_is_a_presence_byte_then_the_value() {
    let mut absent = Vec::new();
    encode_option::<u64>(None, &mut absent);
    assert_eq!(absent, [0]);
    let mut present = Vec::new();
    encode_option(Some(&0x0102_u64), &mut present);
    assert_eq!(present, [1, 2, 1, 0, 0, 0, 0, 0, 0]);

    let mut reader = Reader::new(&absent);
    assert_eq!(decode_option::<u64>(&mut reader, "Test.field"), Ok(None));
    assert_eq!(reader.remaining_len(), 0);
    let mut reader = Reader::new(&present);
    assert_eq!(
        decode_option::<u64>(&mut reader, "Test.field"),
        Ok(Some(0x0102))
    );
    assert_eq!(reader.remaining_len(), 0);
}

#[test]
fn test_an_optional_field_takes_no_presence_byte_but_zero_and_one() {
    for tag in [2, 0xff] {
        let bytes = [tag, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            decode_option::<u64>(&mut Reader::new(&bytes), "Test.field"),
            Err(DecodeError::UnknownTag {
                type_name: "Test.field",
                tag
            })
        );
    }
    // No presence byte, and a present value cut short.
    assert_eq!(
        decode_option::<u64>(&mut Reader::new(&[]), "Test.field"),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
    assert_eq!(
        decode_option::<u64>(&mut Reader::new(&[1, 2, 1]), "Test.field"),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 2
        })
    );
}

#[test]
fn test_an_optional_list_is_written_and_read_by_the_callers_functions() {
    let items = vec![7_u64, 9];
    let mut bytes = Vec::new();
    encode_option_with(Some(&items), &mut bytes, |items, out| {
        encode_list(items, out)
    });
    assert_eq!(bytes.len(), 1 + 4 + 2 * 8);
    assert_eq!(bytes[..5], [1, 2, 0, 0, 0]);
    let read_list = |reader: &mut Reader<'_>, cap| {
        decode_option_with(reader, "Test.items", |reader| {
            decode_list::<u64>(reader, "Test.items", cap)
        })
    };
    assert_eq!(read_list(&mut Reader::new(&bytes), 2), Ok(Some(items)));
    // The caller's cap still applies to a present value.
    assert_eq!(
        read_list(&mut Reader::new(&bytes), 1),
        Err(DecodeError::LengthOverCap {
            type_name: "Test.items",
            len: 2,
            cap: 1
        })
    );
    assert_eq!(read_list(&mut Reader::new(&[0]), 1), Ok(None));
}

#[test]
fn test_the_cap_sets_the_count_width_even_for_empty_lists() {
    type Bytes = BoundedVec<u8, 255>;
    type Wider = BoundedVec<u8, 256>;
    let wide = Wider::new(vec![1; 256]).unwrap();
    assert_eq!(wide.len(), 256);
    assert_eq!(&wide.encode()[..2], &[0, 1]);
    assert_eq!(decode_exact::<Wider>(&wide.encode()), Ok(wide));
    assert_eq!(Wider::new(vec![]).unwrap().encode(), [0, 0]);
    assert_eq!(
        decode_exact::<Wider>(&[0]),
        Err(DecodeError::UnexpectedEnd {
            needed: 2,
            remaining: 1
        })
    );
    assert_eq!(
        decode_exact::<Wider>(&[1, 1]),
        Err(DecodeError::LengthOverCap {
            type_name: "BoundedVec",
            len: 257,
            cap: 256,
        })
    );
    let full = Bytes::new(vec![1; 255]).unwrap();
    let bytes = full.encode();
    assert_eq!(
        Bytes::new(vec![1; 256]),
        Err(OverCapError { len: 256, cap: 255 })
    );
    assert_eq!(bytes.len(), 256);
    assert_eq!(bytes[0], 255);
    assert_eq!(decode_exact::<Bytes>(&bytes), Ok(full));
    assert_eq!(Bytes::new(vec![]).unwrap().encode(), [0]);
    let mut general = Vec::new();
    encode_list(&[1u8], &mut general);
    assert_eq!(general, [1, 0, 0, 0, 1]);
}
