//! A block's height in its chain. The chain itself is the peer protocol's (`starknet-pq-p2p`);
//! this crate holds the number alone, which wallets, miners and nodes all name blocks by.

use core::fmt;
use core::ops::{Add, Sub};

use crate::decimal_string_json;
use crate::{Decode, DecodeError, Encode, Reader};

/// A block height: genesis is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Height(pub u64);

impl Height {
    pub const GENESIS: Self = Self(0);

    /// `self + count`, saturating.
    pub const fn plus(self, count: u64) -> Self {
        Self(self.0.saturating_add(count))
    }

    /// `self - count`, or `None` below genesis.
    pub const fn minus(self, count: u64) -> Option<Self> {
        match self.0.checked_sub(count) {
            Some(height) => Some(Self(height)),
            None => None,
        }
    }
}

decimal_string_json!(Height);

impl Add<u64> for Height {
    type Output = Self;

    fn add(self, count: u64) -> Self {
        self.plus(count)
    }
}

impl Sub<Height> for Height {
    type Output = u64;

    /// Blocks from `other` up to `self`; saturates at 0 when `other` is above `self`.
    fn sub(self, other: Height) -> u64 {
        self.0.saturating_sub(other.0)
    }
}

impl fmt::Display for Height {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Encode for Height {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for Height {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

#[cfg(test)]
#[path = "height_test.rs"]
mod height_test;
