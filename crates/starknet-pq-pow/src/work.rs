//! The work a chain of blocks represents (design §2.0).

use core::fmt;

use ruint::aliases::U256;
use starknet_pq_primitives::{Decode, DecodeError, Encode, Reader};

/// Bytes of an encoded [`Work`].
pub const WORK_BYTES: usize = 32;

/// Accumulated proof of work: the expected number of hash attempts a chain represents, summed
/// over its blocks from each block's target (design §2.0). A 256-bit number, as Bitcoin's
/// chain work is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Work(U256);

impl Work {
    pub const ZERO: Self = Self(U256::ZERO);

    /// The work whose big-endian bytes are `bytes`.
    pub const fn from_be_bytes(bytes: [u8; WORK_BYTES]) -> Self {
        Self(U256::from_be_bytes(bytes))
    }

    /// The work as big-endian bytes.
    pub const fn to_be_bytes(self) -> [u8; WORK_BYTES] {
        self.0.to_be_bytes()
    }

    /// The work of a chain of work `self` extended by a block of work `other`.
    ///
    /// # Panics
    ///
    /// When the sum does not fit 256 bits, which no chain reaches: a block's work is at most
    /// 2^192 hashes, by the hardest target a header may hold
    /// ([`crate::compact_target::CompactTarget::HARDEST`]), and a chain has fewer than 2^64
    /// blocks.
    pub fn plus(self, other: Self) -> Self {
        Self(self.0.checked_add(other.0).expect(
            "a chain's work fits 256 bits: a block's is at most 2^192 and a chain has fewer \
             than 2^64 blocks",
        ))
    }
}

impl From<u128> for Work {
    fn from(hashes: u128) -> Self {
        Self(U256::from(hashes))
    }
}

/// As a decimal number of hashes.
impl fmt::Display for Work {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// 32 bytes, little-endian, as every integer of this encoding.
impl Encode for Work {
    fn encode_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0.to_le_bytes::<WORK_BYTES>());
    }
}

impl Decode for Work {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader
            .take_array::<WORK_BYTES>()
            .map(|bytes| Self(U256::from_le_bytes(bytes)))
    }
}

#[cfg(test)]
#[path = "work_test.rs"]
mod work_test;
