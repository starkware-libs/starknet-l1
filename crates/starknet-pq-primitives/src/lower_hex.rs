//! Lowercase hex digits, as every text form of this ledger writes bytes.

/// The value of `digit`, one of `0` to `9` and `a` to `f`; `None` for any other byte, an
/// uppercase digit included.
pub const fn lower_hex_digit_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

/// Appends `bytes` to `hex` in lowercase hex, two digits a byte, the high digit first.
pub fn push_lower_hex(bytes: &[u8], hex: &mut String) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    hex.reserve(2 * bytes.len());
    for byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
}

/// The prefix of a byte string's text form.
pub const HEX_PREFIX: &str = "0x";

/// `bytes` as [`HEX_PREFIX`] and their lowercase hex, the text form of a byte string.
pub fn to_prefixed_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(HEX_PREFIX.len() + 2 * bytes.len());
    hex.push_str(HEX_PREFIX);
    push_lower_hex(bytes, &mut hex);
    hex
}

/// Serializes `bytes` as [`to_prefixed_hex`] writes them.
#[cfg(feature = "serde")]
pub fn serialize_prefixed_hex<S: serde::Serializer>(
    bytes: &[u8],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&to_prefixed_hex(bytes))
}

#[cfg(test)]
#[path = "lower_hex_test.rs"]
mod lower_hex_test;
