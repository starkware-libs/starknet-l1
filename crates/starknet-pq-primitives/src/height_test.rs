use crate::height::Height;
use crate::{DecodeError, Encode, decode_exact};

#[test]
fn test_height_arithmetic_saturates() {
    assert_eq!(Height(5) + 3, Height(8));
    assert_eq!(Height(5) - Height(3), 2);
    assert_eq!(Height(3) - Height(5), 0);
    assert_eq!(Height(3).minus(4), None);
    assert_eq!(Height(3).minus(3), Some(Height::GENESIS));
    assert_eq!(Height(u64::MAX).plus(1), Height(u64::MAX));
}

#[test]
fn test_a_height_encodes_as_8_little_endian_bytes_and_reads_back() {
    let height = Height(0x0102_0304_0506_0708);
    assert_eq!(height.encode(), vec![8, 7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(decode_exact::<Height>(&height.encode()), Ok(height));
    assert_eq!(
        decode_exact::<Height>(&[0u8; 7]),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        })
    );
}
