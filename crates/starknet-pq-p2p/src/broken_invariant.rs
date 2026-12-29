//! The rules of the state that execution relies on and finds broken.

pub use crate::delayed_queue_in_block::DelayedQueueError;
use crate::hash::{Address, TxHash};

/// A rule of the state that a row breaks, found while executing a transaction or releasing a
/// delayed transfer. No transaction causes one and no transaction can avoid one: the node's
/// own writes keep each rule, so one that is broken means the state is not what the node
/// wrote. A refusal of a transaction for what it asks is a
/// [`TxFailure`](crate::tx_execution::TxFailure) of its own.
///
/// One case here is no broken rule: [`DelayedQueueError::SequenceNumbersExhausted`], which
/// the queue reaches after 2^64 - 1 queued transfers on a state the node wrote. No chain
/// gets there, so it has no case of its own; like the others it is nothing a transaction
/// can avoid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokenInvariant {
    /// The queue of delayed transfers refused a write: a broken rule of the queue, or every
    /// sequence number given out ([`DelayedQueueError::SequenceNumbersExhausted`]).
    DelayedQueue(DelayedQueueError),
    /// The release phase read the delayed transfer `tx_hash`, whose sender has no policy row: a
    /// transfer waits only once its account has one.
    DelayedTransferSenderHasNoPolicy { tx_hash: TxHash },
    /// The delayed transfer `tx_hash` was requested under a cancel count above its sender's: a
    /// transfer copies its sender's count at its request, and the count only grows.
    CancelCountAboveSender { tx_hash: TxHash },
    /// The fee of the delayed transfer `tx_hash` is above the sum its sender's record holds for
    /// all of its waiting transfers.
    WaitingFeesBelowTransferFee { tx_hash: TxHash },
    /// The amounts of a delayed transfer do not sum to a `u128`: a transfer whose amounts do
    /// not is refused at its request.
    DelayedAmountsOverflow,
    /// A credit takes the balance of `recipient` past a `u128`: every amount credited came out
    /// of another balance, and a network's whole supply fits a `u128`.
    CreditOverflow { recipient: Address },
}
