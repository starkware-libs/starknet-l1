//! Canonical encoding.
//!
//! Every hash and every wire message uses this one encoding, and decoding accepts only its
//! canonical form:
//!
//! 1. Integers are fixed-width little-endian.
//! 2. Digests are their raw bytes.
//! 3. Enums use a one-byte tag followed by the variant's fields, except for the two-byte
//!    transfer token ID. Unknown tags are rejected.
//! 4. A `BoundedVec` count is a `u8` for caps up to 255 and a `u16` for larger caps.
//!    General lists and byte strings use a `u32`. Check the count against its cap
//!    before reading or allocating items.
//! 5. Structs are their fields in declaration order, with no padding. An optional field is one
//!    byte, 0 for none or 1 for some, then the value when there is one; any other byte is
//!    rejected. A transaction body includes a zero flags byte after its version.
//!    Transaction metadata carries a two-byte length, zero for none.
//! 6. A decoder must consume its whole input; trailing bytes are an error.
//!
//! These rules, each type's field order and caps, and the ledger's `domain_tags` define
//! the wire format and hashes. For example, `TxBody::tx_hash` hashes the chain ID
//! followed by the encoded body under `TX_HASH_TAG`. There is no external specification.
//! Other implementations, including circuits, must match these rules.
//!
//! The ledger tests check the transaction format against `docs/transaction_vectors.json`
//! and `docs/signed_transaction_vectors.json`.

use core::fmt;

/// Why a byte string is not the canonical encoding of the expected value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A read needed `needed` bytes but only `remaining` were left. Reads are all or nothing, so
    /// `needed` is the whole length of the read that did not fit.
    UnexpectedEnd { needed: usize, remaining: usize },
    /// The value was decoded but `num_bytes` bytes were left over.
    TrailingBytes { num_bytes: usize },
    /// An enum tag that names no variant of `type_name`.
    UnknownTag { type_name: &'static str, tag: u8 },
    /// A length of `len` above the cap `cap` for `type_name`.
    LengthOverCap {
        type_name: &'static str,
        len: u64,
        cap: usize,
    },
    /// A `type_name` that must be non-empty had length zero.
    Empty { type_name: &'static str },
    /// The bytes decoded to fields that are not a `type_name`, for `reason`: a value the type
    /// cannot hold, such as a threshold above the number of keys. Rejected rather than
    /// normalized, so every value has one encoding.
    Invalid {
        type_name: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEnd { needed, remaining } => {
                write!(
                    formatter,
                    "input ended: needed {needed} bytes, {remaining} left"
                )
            }
            Self::TrailingBytes { num_bytes } => {
                write!(formatter, "{num_bytes} trailing bytes after the value")
            }
            Self::UnknownTag { type_name, tag } => {
                write!(formatter, "unknown {type_name} tag {tag}")
            }
            Self::LengthOverCap {
                type_name,
                len,
                cap,
            } => write!(formatter, "{type_name} length {len} is above the cap {cap}"),
            Self::Empty { type_name } => write!(formatter, "{type_name} must not be empty"),
            Self::Invalid { type_name, reason } => {
                write!(formatter, "invalid {type_name}: {reason}")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

/// A value with a canonical byte encoding.
pub trait Encode {
    /// Appends the canonical encoding of `self` to `out`.
    fn encode_to(&self, out: &mut Vec<u8>);

    /// The canonical encoding of `self`.
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_to(&mut out);
        out
    }
}

/// A value that can be read back from its canonical encoding.
pub trait Decode: Sized {
    /// Reads one value from the front of `reader`.
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError>;
}

/// Decodes `bytes` as exactly one `T`, rejecting trailing bytes.
pub fn decode_exact<T: Decode>(bytes: &[u8]) -> Result<T, DecodeError> {
    let mut reader = Reader::new(bytes);
    let value = T::decode_from(&mut reader)?;
    reader.finish()?;
    Ok(value)
}

/// A cursor over input bytes. Every read checks the remaining length first.
#[derive(Debug)]
pub struct Reader<'a> {
    remaining: &'a [u8],
}

impl<'a> Reader<'a> {
    /// A reader over `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    /// Number of unread bytes.
    pub fn remaining_len(&self) -> usize {
        self.remaining.len()
    }

    /// Reject any bytes left after decoding a complete value.
    pub fn finish(self) -> Result<(), DecodeError> {
        match self.remaining_len() {
            0 => Ok(()),
            num_bytes => Err(DecodeError::TrailingBytes { num_bytes }),
        }
    }

    /// The unread bytes, without reading them: for a value whose length only its own bytes
    /// give, measured here and then taken with [`Self::take`].
    pub fn peek_remaining(&self) -> &'a [u8] {
        self.remaining
    }

    /// Takes the next `num_bytes` bytes.
    pub fn take(&mut self, num_bytes: usize) -> Result<&'a [u8], DecodeError> {
        if num_bytes > self.remaining.len() {
            return Err(DecodeError::UnexpectedEnd {
                needed: num_bytes,
                remaining: self.remaining.len(),
            });
        }
        let (taken, rest) = self.remaining.split_at(num_bytes);
        self.remaining = rest;
        Ok(taken)
    }

    /// Takes the next `N` bytes as an array.
    pub fn take_array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let bytes = self.take(N)?;
        Ok(bytes.try_into().expect("take(N) returns exactly N bytes"))
    }

    /// Reads a one-byte enum tag.
    pub fn read_u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take_array::<1>()?[0])
    }

    /// Reads the one-byte flag of `type_name`: 0 is `false` and 1 is `true`. Any other byte is
    /// [`DecodeError::UnknownTag`], so a flag has one encoding.
    pub fn read_bool(&mut self, type_name: &'static str) -> Result<bool, DecodeError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            tag => Err(DecodeError::UnknownTag { type_name, tag }),
        }
    }

    /// Reads a little-endian `u16`.
    pub fn read_u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take_array()?))
    }

    /// Reads a little-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take_array()?))
    }

    /// Reads a little-endian `u64`.
    pub fn read_u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take_array()?))
    }

    /// Reads a little-endian `u128`.
    pub fn read_u128(&mut self) -> Result<u128, DecodeError> {
        Ok(u128::from_le_bytes(self.take_array()?))
    }

    /// Reads a `u32` length prefix and checks it against `cap` before anything else is read.
    pub fn read_len(&mut self, type_name: &'static str, cap: usize) -> Result<usize, DecodeError> {
        let len = self.read_u32()?;
        match usize::try_from(len) {
            Ok(len) if len <= cap => Ok(len),
            _ => Err(DecodeError::LengthOverCap {
                type_name,
                len: u64::from(len),
                cap,
            }),
        }
    }
}

/// Appends a `u32` length prefix.
///
/// # Panics
///
/// If `len` does not fit in a `u32`. Every length written here is bounded by a cap far below
/// `u32::MAX`, enforced when the value was built.
pub fn encode_len(len: usize, out: &mut Vec<u8>) {
    let len = u32::try_from(len).expect("lengths are capped far below u32::MAX");
    out.extend_from_slice(&len.to_le_bytes());
}

/// Appends a `u32` count followed by the items. Use this for a slice or the items
/// of a [`BoundedVec`] when the format uses a four-byte count. For a cap-dependent
/// count, encode the [`BoundedVec`] directly.
///
/// # Panics
///
/// If the count does not fit in a `u32`.
pub fn encode_list<T: Encode>(items: &[T], out: &mut Vec<u8>) {
    encode_len(items.len(), out);
    for item in items {
        item.encode_to(out);
    }
}

/// Reads a list named `type_name` of at most `cap` items: a `u32` count, checked against the cap
/// before anything else is read, then each item.
pub fn decode_list<T: Decode>(
    reader: &mut Reader<'_>,
    type_name: &'static str,
    cap: usize,
) -> Result<Vec<T>, DecodeError> {
    let num_items = reader.read_len(type_name, cap)?;
    // Every item takes at least one byte, so the remaining input also bounds the count.
    let mut items = Vec::with_capacity(num_items.min(reader.remaining_len()));
    for _ in 0..num_items {
        items.push(T::decode_from(reader)?);
    }
    Ok(items)
}

/// The byte before an optional field that is absent.
const OPTION_ABSENT: u8 = 0;
/// The byte before an optional field that is present.
const OPTION_PRESENT: u8 = 1;

/// Appends an optional field: one byte, 0 for `None` and 1 for `Some`, then the value when
/// present.
pub fn encode_option<T: Encode>(field: Option<&T>, out: &mut Vec<u8>) {
    encode_option_with(field, out, T::encode_to);
}

/// [`encode_option`] for a value that `encode_value` writes, such as a list.
pub fn encode_option_with<T>(
    field: Option<&T>,
    out: &mut Vec<u8>,
    encode_value: impl FnOnce(&T, &mut Vec<u8>),
) {
    match field {
        None => out.push(OPTION_ABSENT),
        Some(value) => {
            out.push(OPTION_PRESENT);
            encode_value(value, out);
        }
    }
}

/// Reads the optional field named `field_name` as [`encode_option`] writes it. Any first byte
/// but 0 and 1 is [`DecodeError::UnknownTag`] with `field_name`.
pub fn decode_option<T: Decode>(
    reader: &mut Reader<'_>,
    field_name: &'static str,
) -> Result<Option<T>, DecodeError> {
    decode_option_with(reader, field_name, T::decode_from)
}

/// [`decode_option`] for a value that `decode_value` reads, such as a list with its cap.
pub fn decode_option_with<T>(
    reader: &mut Reader<'_>,
    field_name: &'static str,
    decode_value: impl FnOnce(&mut Reader<'_>) -> Result<T, DecodeError>,
) -> Result<Option<T>, DecodeError> {
    match reader.read_u8()? {
        OPTION_ABSENT => Ok(None),
        OPTION_PRESENT => decode_value(reader).map(Some),
        tag => Err(DecodeError::UnknownTag {
            type_name: field_name,
            tag,
        }),
    }
}

macro_rules! encode_integer {
    ($($int:ty => $read:ident),* $(,)?) => {
        $(
            /// Little-endian, fixed width.
            impl Encode for $int {
                fn encode_to(&self, out: &mut Vec<u8>) {
                    out.extend_from_slice(&self.to_le_bytes());
                }
            }

            impl Decode for $int {
                fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
                    reader.$read()
                }
            }
        )*
    };
}

encode_integer!(u8 => read_u8, u16 => read_u16, u32 => read_u32, u64 => read_u64, u128 => read_u128);

/// A byte string of at most `MAX` bytes.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct BoundedBytes<const MAX: usize>(Vec<u8>);

impl<const MAX: usize> BoundedBytes<MAX> {
    /// Wraps `bytes`, rejecting more than `MAX` bytes.
    pub fn new(bytes: Vec<u8>) -> Result<Self, OverCapError> {
        bounded(bytes, MAX).map(Self)
    }

    /// The bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Number of bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are no bytes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Reads a length-prefixed byte string named `type_name` for error messages.
    pub fn decode_named(
        reader: &mut Reader<'_>,
        type_name: &'static str,
    ) -> Result<Self, DecodeError> {
        let len = reader.read_len(type_name, MAX)?;
        Ok(Self(reader.take(len)?.to_vec()))
    }
}

impl<const MAX: usize> fmt::Debug for BoundedBytes<MAX> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "BoundedBytes(len={})", self.0.len())
    }
}

impl<const MAX: usize> Encode for BoundedBytes<MAX> {
    fn encode_to(&self, out: &mut Vec<u8>) {
        encode_len(self.0.len(), out);
        out.extend_from_slice(&self.0);
    }
}

impl<const MAX: usize> Decode for BoundedBytes<MAX> {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::decode_named(reader, "BoundedBytes")
    }
}

/// A value was longer than its cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverCapError {
    /// The value's length: bytes for a [`BoundedBytes`], items for a [`BoundedVec`].
    pub len: usize,
    /// The cap, in the same unit as `len`.
    pub cap: usize,
}

impl fmt::Display for OverCapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "length {} is above the cap {}",
            self.len, self.cap
        )
    }
}

impl std::error::Error for OverCapError {}

/// Check the length once when taking ownership of a list.
fn bounded<T>(items: Vec<T>, cap: usize) -> Result<Vec<T>, OverCapError> {
    if items.len() > cap {
        return Err(OverCapError {
            len: items.len(),
            cap,
        });
    }
    Ok(items)
}

/// A vector of at most `MAX` items. The declared cap determines the count width.
/// Other formats, such as Bitcoin branches, supply their own length encoding.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize), serde(transparent))]
pub struct BoundedVec<T, const MAX: u16>(Vec<T>);

impl<T, const MAX: u16> BoundedVec<T, MAX> {
    /// Maximum length for allocation and size calculations.
    pub const MAX_LEN: usize = MAX as usize;

    const SHORT_COUNT: bool = MAX <= u8::MAX as u16;

    /// Wraps `items`, rejecting more than `MAX` items.
    pub fn new(items: Vec<T>) -> Result<Self, OverCapError> {
        bounded(items, Self::MAX_LEN).map(Self)
    }

    /// The items.
    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    /// Number of items.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are no items.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T: Decode, const MAX: u16> BoundedVec<T, MAX> {
    /// Reads a length-prefixed vector named `type_name` for error messages.
    pub fn decode_named(
        reader: &mut Reader<'_>,
        type_name: &'static str,
    ) -> Result<Self, DecodeError> {
        let count = if Self::SHORT_COUNT {
            u16::from(reader.read_u8()?)
        } else {
            reader.read_u16()?
        };
        let num_items = usize::from(count);
        if count > MAX {
            return Err(DecodeError::LengthOverCap {
                type_name,
                len: u64::from(count),
                cap: Self::MAX_LEN,
            });
        }
        // Every item takes at least one byte, so the remaining input also bounds the count.
        let mut items = Vec::with_capacity(num_items.min(reader.remaining_len()));
        for _ in 0..num_items {
            items.push(T::decode_from(reader)?);
        }
        Ok(Self(items))
    }
}

impl<T: Encode, const MAX: u16> Encode for BoundedVec<T, MAX> {
    fn encode_to(&self, out: &mut Vec<u8>) {
        if Self::SHORT_COUNT {
            out.push(u8::try_from(self.len()).expect("MAX fits in one byte"));
        } else {
            u16::try_from(self.len())
                .expect("MAX is a u16")
                .encode_to(out);
        }
        for item in &self.0 {
            item.encode_to(out);
        }
    }
}

impl<T: Decode, const MAX: u16> Decode for BoundedVec<T, MAX> {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::decode_named(reader, "BoundedVec")
    }
}

#[cfg(test)]
#[path = "encoding_test.rs"]
mod encoding_test;
