//! The rows a block has put in the queue of delayed transfers and deleted from it while it
//! executes (`docs/agents/ACCOUNT_TX_DESIGN.md`, 2.2), over the head's queue.

use crate::block_state::TableInBlock;
use crate::storage::{DelayedTransfer, DelayedTransferKey, StateRow, StateStorage};

/// Why the queue refused a write. Each is a broken invariant of the state or of the caller,
/// except [`Self::SequenceNumbersExhausted`], which 2^64 - 1 queued transfers reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayedQueueError {
    /// Every sequence number was given out: the counter is at `u64::MAX`, the number after
    /// the last one a row can take.
    SequenceNumbersExhausted,
    /// The queue holds a row under the key a new row would take, so the counter is not above
    /// every sequence number that was given out. Only the row under that exact key is looked
    /// for: a row that holds the same sequence number under another release time is not seen.
    KeyInUse(DelayedTransferKey),
    /// The queue holds no row under the key to delete.
    NoRow(DelayedTransferKey),
}

impl core::fmt::Display for DelayedQueueError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SequenceNumbersExhausted => {
                write!(
                    formatter,
                    "every sequence number of the queue was given out"
                )
            }
            Self::KeyInUse(key) => write!(
                formatter,
                "the queue holds a row under release time {} and sequence number {}, which a \
                 new row would take",
                key.release_time, key.sequence_number
            ),
            Self::NoRow(key) => write!(
                formatter,
                "the queue holds no row under release time {} and sequence number {}",
                key.release_time, key.sequence_number
            ),
        }
    }
}

impl std::error::Error for DelayedQueueError {}

/// What a block wrote to the queue of delayed transfers and to its counter while it executes.
#[derive(Debug)]
pub(crate) struct DelayedQueueInBlock {
    /// The rows the block read by key or wrote; `None` is a row that is absent.
    rows: TableInBlock<DelayedTransferKey, Option<DelayedTransfer>>,
    /// The sequence number the next row takes, under the one key of its table.
    next_sequence_number: TableInBlock<(), u64>,
}

impl DelayedQueueInBlock {
    /// The head's queue, with nothing written.
    pub(crate) fn new() -> Self {
        Self {
            rows: TableInBlock::new(),
            next_sequence_number: TableInBlock::new(),
        }
    }

    /// Puts `delayed_transfer` in the queue, to be released at `release_time`, a timestamp in
    /// seconds: the row takes the next sequence number, and the counter moves past it.
    /// Returns the row's key. On an error nothing is written.
    ///
    /// The counter is trusted to be above every sequence number given out. The one check of
    /// it is the read of the row under the new key ([`DelayedQueueError::KeyInUse`]), which
    /// does not see the same sequence number under another release time.
    ///
    /// The greatest sequence number a row takes is `u64::MAX - 1`: the counter is the number
    /// after the last one given out, and `u64::MAX` is the last value it has.
    pub(crate) fn push(
        &mut self,
        release_time: u64,
        delayed_transfer: DelayedTransfer,
        storage: &impl StateStorage,
    ) -> Result<DelayedTransferKey, DelayedQueueError> {
        let sequence_number = self
            .next_sequence_number
            .read((), || storage.next_delayed_sequence_number());
        let sequence_number_after = sequence_number
            .checked_add(1)
            .ok_or(DelayedQueueError::SequenceNumbersExhausted)?;
        let key = DelayedTransferKey {
            release_time,
            sequence_number,
        };
        if self.rows.read(key, || row_at_head(storage, key)).is_some() {
            return Err(DelayedQueueError::KeyInUse(key));
        }
        self.next_sequence_number
            .write((), sequence_number_after, || {
                storage.next_delayed_sequence_number()
            });
        self.rows
            .write(key, Some(delayed_transfer), || row_at_head(storage, key));
        Ok(key)
    }

    /// Deletes the row under `key`. On an error nothing is written.
    ///
    /// Only the release phase deletes rows, from the front of the queue and none between two that
    /// stay: the state of an interval synced from proofs relies on it.
    pub(crate) fn delete(
        &mut self,
        key: DelayedTransferKey,
        storage: &impl StateStorage,
    ) -> Result<(), DelayedQueueError> {
        if self.rows.read(key, || row_at_head(storage, key)).is_none() {
            return Err(DelayedQueueError::NoRow(key));
        }
        self.rows.write(key, None, || row_at_head(storage, key));
        Ok(())
    }

    /// Marks the point [`Self::rollback`] returns to: the writes so far stay.
    pub(crate) fn checkpoint(&mut self) {
        self.rows.checkpoint();
        self.next_sequence_number.checkpoint();
    }

    /// Takes back every write since the last [`Self::checkpoint`], or since the queue was
    /// made: the rows put in and deleted, and the sequence numbers taken.
    pub(crate) fn rollback(&mut self) {
        self.rows.rollback();
        self.next_sequence_number.rollback();
    }

    /// Every row the block wrote, once however many times it wrote it, and the counter if it
    /// moved: each as it is now, and as it was at the head.
    pub(crate) fn into_written(self) -> impl Iterator<Item = (StateRow, StateRow)> {
        let rows =
            self.rows
                .into_written()
                .map(|(key, delayed_transfer, delayed_transfer_at_head)| {
                    (
                        StateRow::DelayedTransfer(key, delayed_transfer),
                        StateRow::DelayedTransfer(key, delayed_transfer_at_head),
                    )
                });
        let next_sequence_number = self.next_sequence_number.into_written().map(
            |((), next_sequence_number, next_sequence_number_at_head)| {
                (
                    StateRow::DelayedSequence(next_sequence_number),
                    StateRow::DelayedSequence(next_sequence_number_at_head),
                )
            },
        );
        rows.chain(next_sequence_number)
    }
}

/// The row of the head's queue under `key`, `None` when it holds none there.
fn row_at_head(storage: &impl StateStorage, key: DelayedTransferKey) -> Option<DelayedTransfer> {
    storage
        .first_delayed_transfer(key)
        .filter(|(found_key, _)| *found_key == key)
        .map(|(_, delayed_transfer)| delayed_transfer)
}

#[cfg(test)]
#[path = "delayed_queue_in_block_test.rs"]
mod delayed_queue_in_block_test;
