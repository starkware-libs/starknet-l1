//! A logical signing key has one or two public keys in priority order (account design, part 1).

use core::fmt;
use core::iter;

use crate::{Decode, DecodeError, Encode, PublicKey, Reader, SignatureScheme};

/// Both slots together can contribute only one signature to a threshold.
/// The first slot is also the key's position in the policy's canonical order.
///
/// As JSON, a pair: the first public key, then the second or `null` for none.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct LogicalKey(
    /// The first slot.
    PublicKey,
    /// The second slot, if the key has one.
    Option<PublicKey>,
);

impl LogicalKey {
    /// Preserves the configured order, even if the second scheme has a lower wire tag.
    ///
    /// # Errors
    ///
    /// Returns [`RepeatedHash`] if both schemes use the same hash function.
    pub fn new(first: PublicKey, second: Option<PublicKey>) -> Result<Self, RepeatedHash> {
        if let Some(other) = &second
            && hash_function(first.scheme()) == hash_function(other.scheme())
        {
            return Err(RepeatedHash);
        }
        Ok(Self(first, second))
    }

    /// Determines the order of logical keys independently of the scheme selected at inclusion.
    pub(crate) fn first_slot(&self) -> &PublicKey {
        let Self(first, _) = self;
        first
    }

    /// The one or two slots, in the configured order.
    pub fn slots(&self) -> impl Iterator<Item = &PublicKey> {
        let Self(first, second) = self;
        iter::once(first).chain(second.as_ref())
    }

    /// The slot that signs at inclusion: the first whose scheme is not one of `unsafe_schemes`.
    /// If every slot's scheme is, the first slot still signs.
    pub fn select(&self, unsafe_schemes: &[SignatureScheme]) -> &PublicKey {
        self.slots()
            .find(|slot| !unsafe_schemes.contains(&slot.scheme()))
            .unwrap_or(self.first_slot())
    }
}

/// One byte for the slot count, then each public key with its own scheme tag.
impl Encode for LogicalKey {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self(_, second) = self;
        out.push(if second.is_some() { 2 } else { 1 });
        for slot in self.slots() {
            slot.encode_to(out);
        }
    }
}

impl Decode for LogicalKey {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let count = reader.read_u8()?;
        match count {
            0 => {
                return Err(DecodeError::Empty {
                    type_name: "LogicalKey",
                });
            }
            1 | 2 => {}
            _ => {
                return Err(DecodeError::LengthOverCap {
                    type_name: "LogicalKey",
                    len: u64::from(count),
                    cap: 2,
                });
            }
        }
        let first = PublicKey::decode_from(reader)?;
        let second = (count == 2)
            .then(|| PublicKey::decode_from(reader))
            .transpose()?;
        Self::new(first, second).map_err(|RepeatedHash| DecodeError::Invalid {
            type_name: "LogicalKey",
            reason: REPEATED_HASH_REASON,
        })
    }
}

/// Two parameter sets of one hash function cannot back the same logical key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepeatedHash;

impl fmt::Display for RepeatedHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(REPEATED_HASH_REASON)
    }
}

impl std::error::Error for RepeatedHash {}

const REPEATED_HASH_REASON: &str = "both slots of a logical key use the same hash function";

#[derive(PartialEq, Eq)]
enum HashFunction {
    Sha2,
    Blake2s,
}

fn hash_function(scheme: SignatureScheme) -> HashFunction {
    match scheme {
        SignatureScheme::SlhDsaSha2_128s | SignatureScheme::SlhDsaSha2_128f => HashFunction::Sha2,
        SignatureScheme::SlhBlake2s128s | SignatureScheme::SlhBlake2s128f => HashFunction::Blake2s,
    }
}

#[cfg(test)]
#[path = "logical_key_test.rs"]
mod logical_key_test;
