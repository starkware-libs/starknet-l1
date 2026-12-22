use super::*;

#[test]
fn test_each_lowercase_digit_has_its_value() {
    for (value, digit) in (0_u8..).zip(*b"0123456789abcdef") {
        assert_eq!(lower_hex_digit_value(digit), Some(value));
    }
}

#[test]
fn test_push_lower_hex_appends_two_digits_a_byte() {
    let mut hex = String::from("0x");
    push_lower_hex(&[0x00, 0x0f, 0xa0, 0xff], &mut hex);
    assert_eq!(hex, "0x000fa0ff");
    push_lower_hex(&[], &mut hex);
    assert_eq!(hex, "0x000fa0ff");
}

#[test]
fn test_to_prefixed_hex_writes_0x_and_two_digits_a_byte() {
    assert_eq!(to_prefixed_hex(&[]), "0x");
    assert_eq!(to_prefixed_hex(&[0x00, 0x0f, 0xa0, 0xff]), "0x000fa0ff");
}

#[test]
fn test_every_byte_writes_digits_that_read_back() {
    for byte in 0..=u8::MAX {
        let mut hex = String::new();
        push_lower_hex(&[byte], &mut hex);
        let [high, low] = hex.as_bytes() else {
            panic!("{hex:?} is not two digits");
        };
        assert_eq!(
            lower_hex_digit_value(*high).zip(lower_hex_digit_value(*low)),
            Some((byte >> 4, byte & 0x0f)),
            "byte {byte}"
        );
    }
}

#[test]
fn test_every_other_byte_is_no_digit() {
    for byte in 0..=u8::MAX {
        if !b"0123456789abcdef".contains(&byte) {
            assert_eq!(lower_hex_digit_value(byte), None, "byte {byte}");
        }
    }
}
