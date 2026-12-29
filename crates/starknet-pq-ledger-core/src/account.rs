//! Account records: what the state holds for an address.

use crate::encoding::{Decode, DecodeError, Encode, Reader};
use crate::transaction::{Amount, Nonce};

/// The balance, nonce, waiting fees and cancel count of one account. The policy and watcher
/// history have their own rows.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct AccountRecord {
    /// The STRK the account holds and can spend, in base units.
    pub balance: Amount,
    /// The nonce the account's next transaction must carry.
    pub nonce: Nonce,
    /// The fees paid for this account's delayed transfers that still wait, in base units. A policy
    /// change that cancels transfers cancels them all and sets this to zero.
    pub waiting_fees: Amount,
    /// How many times the account canceled its delayed transfers: once for each accepted policy
    /// change that cancels transfers.
    pub cancel_count: CancelCount,
}

/// Number of times an account canceled its delayed transfers. A delayed transfer records the
/// count it was requested under, and is canceled once the account's count is another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct CancelCount(pub u32);

impl CancelCount {
    /// The count after one more cancel, or `None` at `u32::MAX`: the count never returns to a
    /// value a transfer that still waits was requested under.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

/// As a `u32`: 4 bytes, little-endian.
impl Encode for CancelCount {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for CancelCount {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u32().map(Self)
    }
}

#[cfg(test)]
#[path = "account_test.rs"]
mod account_test;
