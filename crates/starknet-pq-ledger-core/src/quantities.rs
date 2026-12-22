//! Gas and its price per unit. [`GasAmount::checked_mul`] gives the fee in STRK base units.

use core::fmt;

use starknet_pq_primitives::decimal_string_json;

use crate::encoding::{Decode, DecodeError, Encode, Reader};
use crate::transaction::Amount;

/// An amount of gas, in gas units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct GasAmount(pub u64);

impl GasAmount {
    /// `self + other`, or `None` if the sum does not fit a `u64`.
    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }

    /// `self - other`, or `None` if `other` is above `self`.
    pub const fn checked_sub(self, other: Self) -> Option<Self> {
        match self.0.checked_sub(other.0) {
            Some(difference) => Some(Self(difference)),
            None => None,
        }
    }

    /// The fee of this much gas at `price` per unit, or `None` if it does not fit a `u128`.
    pub const fn checked_mul(self, price: GasPrice) -> Option<Amount> {
        // Lossless: a `u64` widens to a `u128`.
        match price.0.checked_mul(self.0 as u128) {
            Some(fee) => Some(Amount(fee)),
            None => None,
        }
    }
}

impl fmt::Display for GasAmount {
    /// The amount in gas units, as a plain integer.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// As a `u64`: 8 bytes, little-endian.
impl Encode for GasAmount {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for GasAmount {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

decimal_string_json!(GasAmount);

/// Bytes of an encoded [`GasPrice`].
pub const GAS_PRICE_BYTES: usize = 16;

/// A price per unit of gas, in base units of STRK.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct GasPrice(pub u128);

impl fmt::Display for GasPrice {
    /// The price in base units per unit of gas, as a plain integer.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// As a `u128`: 16 bytes, little-endian, the bytes of an `Amount` of the same number.
impl Encode for GasPrice {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for GasPrice {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u128().map(Self)
    }
}

decimal_string_json!(GasPrice);

#[cfg(test)]
#[path = "quantities_test.rs"]
mod quantities_test;
