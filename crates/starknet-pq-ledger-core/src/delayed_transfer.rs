//! What the state holds for a transfer that waits out a delay: one row of the queue of delayed
//! transfers, and the key that orders the queue.
//!
//! The queue is one ordered table, `delayed_transfers` (`docs/agents/ACCOUNT_TX_DESIGN.md`,
//! 2.1). A transfer enters under a [`DelayedTransferKey`] and leaves at the head; nothing reads
//! or removes a row in the middle. A transfer that waits writes its row, and a block's release
//! phase deletes it or writes it again under a later key. The sender's account record holds the
//! sum of the fees of its waiting transfers ([`crate::AccountRecord::waiting_fees`]).

use core::fmt;

use crate::block_time::{MAX_BLOCK_TIMESTAMP, read_block_timestamp};
use crate::encoding::{Decode, DecodeError, Encode, Reader};
use crate::transaction::{Amount, Transfers, TxHash};
use crate::{Address, CancelCount};

/// Bytes of an encoded [`DelayedTransferKey`]: two `u64`.
pub const DELAYED_TRANSFER_KEY_BYTES: usize = 16;

/// Where a delayed transfer stands in the queue. The queue's order is this type's: by release
/// time, then by sequence number, so transfers that share a release time leave in the order
/// they got it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DelayedTransferKey {
    /// First block timestamp, in Unix seconds, at which the queue may process this transfer.
    pub release_time: u64,
    /// The value of the state's counter that the transfer took when it was put in the queue,
    /// at its request and again each time it is rescheduled. No two rows share one.
    pub sequence_number: u64,
}

impl DelayedTransferKey {
    /// The key as the table holds it: the release time, then the sequence number, each
    /// big-endian, so that the order of the bytes is the order of the keys. The canonical
    /// encoding's integers are little-endian ([`crate::encoding`]); a key is in no hash and
    /// no message, and an ordered table needs this order.
    pub fn to_bytes(self) -> [u8; DELAYED_TRANSFER_KEY_BYTES] {
        let mut bytes = [0; DELAYED_TRANSFER_KEY_BYTES];
        let (release_time, sequence_number) = bytes.split_at_mut(8);
        release_time.copy_from_slice(&self.release_time.to_be_bytes());
        sequence_number.copy_from_slice(&self.sequence_number.to_be_bytes());
        bytes
    }

    /// The least key above this one: the next sequence number at the same release time, or
    /// sequence number 0 at the next release time when this one has the last. `None` for the
    /// greatest key, which has none above it. A reader that walks the queue asks for the
    /// first row at or after this.
    pub fn successor(self) -> Option<Self> {
        match self.sequence_number.checked_add(1) {
            Some(sequence_number) => Some(Self {
                release_time: self.release_time,
                sequence_number,
            }),
            None => Some(Self {
                release_time: self.release_time.checked_add(1)?,
                sequence_number: 0,
            }),
        }
    }

    /// The key that [`Self::to_bytes`] gives `bytes` for. Every 16 bytes are a key.
    pub fn from_bytes(bytes: [u8; DELAYED_TRANSFER_KEY_BYTES]) -> Self {
        let (release_time, sequence_number) = bytes.split_at(8);
        Self {
            release_time: u64::from_be_bytes(
                release_time.try_into().expect("the first 8 of 16 bytes"),
            ),
            sequence_number: u64::from_be_bytes(
                sequence_number.try_into().expect("the last 8 of 16 bytes"),
            ),
        }
    }
}

/// Why fields are not a delayed transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayedTransferError {
    /// The request time exceeds the last valid block timestamp.
    InvalidTimestamp { requested_at: u64 },
    /// The request is said to have paid for more new records than it has transfers. Each
    /// transfer creates at most one record, its recipient's.
    MoreRecordsThanTransfers,
}

impl DelayedTransferError {
    /// The rule the fields broke, for [`DecodeError::Invalid`].
    const fn reason(self) -> &'static str {
        match self {
            Self::InvalidTimestamp { .. } => "request time exceeds the maximum block timestamp",
            Self::MoreRecordsThanTransfers => "more records paid for than transfers",
        }
    }
}

impl fmt::Display for DelayedTransferError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for DelayedTransferError {}

/// A queued transfer and the information needed to release it.
///
/// Encoded as its fields in declaration order: 93 bytes, then the transfers in the encoding the
/// transaction carries them in. A transfer to one recipient is 142 bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DelayedTransfer {
    tx_hash: TxHash,
    sender: Address,
    requested_at: u64,
    cancel_count: CancelCount,
    fee: Amount,
    num_records_paid_for: u8,
    transfers: Transfers,
}

impl DelayedTransfer {
    /// A delayed transfer from its fields.
    ///
    /// # Errors
    ///
    /// Rejects `requested_at` above [`MAX_BLOCK_TIMESTAMP`] or `num_records_paid_for` above
    /// the number of `transfers`.
    pub fn new(
        tx_hash: TxHash,
        sender: Address,
        requested_at: u64,
        cancel_count: CancelCount,
        fee: Amount,
        num_records_paid_for: u8,
        transfers: Transfers,
    ) -> Result<Self, DelayedTransferError> {
        if requested_at > MAX_BLOCK_TIMESTAMP {
            return Err(DelayedTransferError::InvalidTimestamp { requested_at });
        }
        if usize::from(num_records_paid_for) > transfers.len() {
            return Err(DelayedTransferError::MoreRecordsThanTransfers);
        }
        Ok(Self {
            tx_hash,
            sender,
            requested_at,
            cancel_count,
            fee,
            num_records_paid_for,
            transfers,
        })
    }

    /// The hash of the transaction that requested the transfer.
    pub const fn tx_hash(&self) -> TxHash {
        self.tx_hash
    }

    /// The account that requested the transfer, which pays its amounts at the release.
    pub const fn sender(&self) -> Address {
        self.sender
    }

    /// The timestamp, in seconds, of the block that included the request. A reschedule keeps
    /// it.
    pub const fn requested_at(&self) -> u64 {
        self.requested_at
    }

    /// The sender's cancel count when the transfer was requested. The row is dead once the
    /// sender's count is another: a policy change of the sender canceled it since.
    pub const fn cancel_count(&self) -> CancelCount {
        self.cancel_count
    }

    /// The fee the request paid at inclusion. It counts toward the sender's `delayed_fee_cap` until
    /// the transfer is released, dropped or canceled.
    pub const fn fee(&self) -> Amount {
        self.fee
    }

    /// How many new account records the request paid to create: the recipients that had no
    /// record at the request, at most the number of transfers.
    pub const fn num_records_paid_for(&self) -> u8 {
        self.num_records_paid_for
    }

    /// What the release pays: the request's transfers, as the transaction carried them.
    pub const fn transfers(&self) -> &Transfers {
        &self.transfers
    }
}

impl Encode for DelayedTransfer {
    fn encode_to(&self, out: &mut Vec<u8>) {
        let Self {
            tx_hash,
            sender,
            requested_at,
            cancel_count,
            fee,
            num_records_paid_for,
            transfers,
        } = self;
        tx_hash.encode_to(out);
        sender.encode_to(out);
        requested_at.encode_to(out);
        cancel_count.encode_to(out);
        fee.encode_to(out);
        num_records_paid_for.encode_to(out);
        transfers.encode_to(out);
    }
}

impl Decode for DelayedTransfer {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let tx_hash = TxHash::decode_from(reader)?;
        let sender = Address::decode_from(reader)?;
        let requested_at = read_block_timestamp(reader, "DelayedTransfer")?;
        let cancel_count = CancelCount::decode_from(reader)?;
        let fee = Amount::decode_from(reader)?;
        let num_records_paid_for = reader.read_u8()?;
        let transfers = Transfers::decode_named(reader, "DelayedTransfer.transfers")?;
        Self::new(
            tx_hash,
            sender,
            requested_at,
            cancel_count,
            fee,
            num_records_paid_for,
            transfers,
        )
        .map_err(|error| DecodeError::Invalid {
            type_name: "DelayedTransfer",
            reason: error.reason(),
        })
    }
}

#[cfg(test)]
#[path = "delayed_transfer_test.rs"]
mod delayed_transfer_test;
