//! What the API was asked and how it answered, since the process started, for the process's
//! metrics: the time each method took to answer, what became of each submission, and how many
//! accounts sent one lately.

use core::array;
use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use starknet_pq_metrics::histogram::Histogram;
use starknet_pq_p2p::hash::Address;

use crate::api_error::ApiError;
use crate::method_results::StatusName;
use crate::rpc_methods::{
    GET_ACCOUNT, GET_BLOCK, GET_FORKS, GET_HEAD, GET_NETWORK, GET_TRANSACTION_STATUS,
    SUBMIT_TRANSACTION,
};
use crate::sender_window::SenderWindow;

/// The upper bounds of the buckets of the time a call took, in milliseconds. A read takes
/// about one, and a submission as long as its signatures take to verify, after its wait.
const CALL_TIME_BOUNDS_MS: [u64; 12] = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000];

/// A method the API serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiMethod {
    GetNetwork,
    GetHead,
    GetForks,
    GetAccount,
    SubmitTransaction,
    GetTransactionStatus,
    GetBlock,
}

impl ApiMethod {
    /// Every method, in the order of the counts.
    pub const ALL: [Self; 7] = [
        Self::GetNetwork,
        Self::GetHead,
        Self::GetForks,
        Self::GetAccount,
        Self::SubmitTransaction,
        Self::GetTransactionStatus,
        Self::GetBlock,
    ];

    /// The name a caller gives, which is also the metric's `method` label.
    pub const fn name(self) -> &'static str {
        match self {
            Self::GetNetwork => GET_NETWORK,
            Self::GetHead => GET_HEAD,
            Self::GetForks => GET_FORKS,
            Self::GetAccount => GET_ACCOUNT,
            Self::SubmitTransaction => SUBMIT_TRANSACTION,
            Self::GetTransactionStatus => GET_TRANSACTION_STATUS,
            Self::GetBlock => GET_BLOCK,
        }
    }
}

/// What a submission was answered: where the node holds the transaction, or the kind of the
/// error, several of the API's errors to a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitAnswer {
    /// The transaction is in the pool.
    Pool,
    /// The transaction is in a block already.
    Included,
    /// The parameters or the transaction's bytes do not decode, and the API has no error that
    /// says more: one that names the signatures or the account policy is counted under
    /// [`Self::Authorization`] or [`Self::RuleNotMet`].
    Malformed,
    /// The signatures are not the ones the account's policy asks for, do not verify, or are not
    /// a list a transaction can have.
    Authorization,
    Nonce,
    InsufficientFunds,
    /// The price is outside the network's bounds.
    Price,
    PoolFull,
    /// The sender's transaction in the pool is not to be replaced by this one.
    Replacement,
    /// Any other rule on what a transaction does, or an account policy that is not valid, also
    /// where that is why the bytes do not decode: the API has one error for both.
    RuleNotMet,
    /// The node failed.
    Internal,
}

impl SubmitAnswer {
    /// Every answer, in the order of the counts.
    pub const ALL: [Self; 11] = [
        Self::Pool,
        Self::Included,
        Self::Malformed,
        Self::Authorization,
        Self::Nonce,
        Self::InsufficientFunds,
        Self::Price,
        Self::PoolFull,
        Self::Replacement,
        Self::RuleNotMet,
        Self::Internal,
    ];

    /// The value of the metric's `outcome` label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pool => "pool",
            Self::Included => "included",
            Self::Malformed => "malformed",
            Self::Authorization => "authorization",
            Self::Nonce => "nonce",
            Self::InsufficientFunds => "insufficient_funds",
            Self::Price => "price",
            Self::PoolFull => "pool_full",
            Self::Replacement => "replacement",
            Self::RuleNotMet => "rule_not_met",
            Self::Internal => "internal",
        }
    }
}

impl From<StatusName> for SubmitAnswer {
    fn from(status: StatusName) -> Self {
        match status {
            StatusName::Pool => Self::Pool,
            StatusName::Included => Self::Included,
        }
    }
}

impl From<&ApiError> for SubmitAnswer {
    fn from(error: &ApiError) -> Self {
        match error {
            ApiError::InvalidParams | ApiError::MalformedTransaction => Self::Malformed,
            ApiError::InvalidSignature { .. }
            | ApiError::DuplicateSigner { .. }
            | ApiError::InvalidSignatureOrder { .. }
            | ApiError::SignatureCountMismatch { .. }
            | ApiError::UnauthorizedKey { .. }
            | ApiError::WrongSignatureScheme { .. }
            | ApiError::RoleDisabled { .. }
            | ApiError::InvalidTripletIndex => Self::Authorization,
            ApiError::NonceTooLow { .. } | ApiError::NonceTooHigh { .. } => Self::Nonce,
            ApiError::InsufficientFunds => Self::InsufficientFunds,
            ApiError::PriceAboveMaximum | ApiError::PriceBelowMinimum => Self::Price,
            ApiError::PoolFull => Self::PoolFull,
            ApiError::ReplacementUnderpriced { .. } | ApiError::ReplacementNotAllowed { .. } => {
                Self::Replacement
            }
            ApiError::ArithmeticOverflow
            | ApiError::ZeroTransferAmount
            | ApiError::SelfTransfer
            | ApiError::DuplicateRecipient
            | ApiError::InvalidRecipientOrder
            | ApiError::TransferBlocked
            | ApiError::DelayedFeeCapExceeded
            | ApiError::InvalidAccountPolicy
            | ApiError::ChangeDelayLongerThanPending
            | ApiError::ChangeReplacementTooEarly { .. }
            | ApiError::StopActionsRequired
            | ApiError::InvalidAlertLevel
            | ApiError::AlertLevelUnchanged
            | ApiError::AlertLoweringTooEarly { .. } => Self::RuleNotMet,
            // The last four are answers to a read or to a call no method ran for: a
            // submission answered with one is a fault of the node.
            ApiError::Internal { .. }
            | ApiError::HeadMoved { .. }
            | ApiError::WrongPath { .. }
            | ApiError::SubmissionBatch
            | ApiError::BlockPruned => Self::Internal,
        }
    }
}

/// The counts, those of a kind in the order of its `ALL`. Each is read on its own, so a call
/// answered meanwhile can be in one and not yet in another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiCounts {
    /// The time the answered calls of each method took.
    pub call_times: [Histogram; ApiMethod::ALL.len()],
    pub submissions: [u64; SubmitAnswer::ALL.len()],
    /// Distinct senders whose submissions returned `pool` in the last hour, including retries.
    pub num_recent_senders: usize,
}

/// The counters of one API server, which its methods share.
#[derive(Debug)]
pub struct ApiCounters {
    call_times: Mutex<[Histogram; ApiMethod::ALL.len()]>,
    submissions: [AtomicU64; SubmitAnswer::ALL.len()],
    recent_senders: Mutex<SenderWindow>,
}

impl Default for ApiCounters {
    fn default() -> Self {
        Self {
            call_times: Mutex::new(array::from_fn(|_| Histogram::new(&CALL_TIME_BOUNDS_MS))),
            submissions: Default::default(),
            recent_senders: Mutex::default(),
        }
    }
}

impl ApiCounters {
    /// One more call of `method` answered, after `duration`.
    pub fn count_call(&self, method: ApiMethod, duration: Duration) {
        // A metric: a duration past the range is counted as its end.
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.call_times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)[method as usize]
            .observe_ms(duration_ms);
    }

    /// One more submission that was answered `answer`.
    pub fn count_submission(&self, answer: SubmitAnswer) {
        // A metric: it wraps at 2^64.
        self.submissions[answer as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// A verified submission from `sender` returned `pool` at `now`.
    pub fn count_sender(&self, sender: Address, now: Instant) {
        self.recent_senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(sender, now);
    }

    /// The counts at `now`.
    pub fn counts(&self, now: Instant) -> ApiCounts {
        // The lock of the call times is released before that of the senders is taken, which is
        // held while all of them are gone through.
        let call_times = self
            .call_times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let num_recent_senders = self
            .recent_senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .num_recent(now);
        ApiCounts {
            call_times,
            submissions: array::from_fn(|index| self.submissions[index].load(Ordering::Relaxed)),
            num_recent_senders,
        }
    }
}

#[cfg(test)]
#[path = "api_counters_test.rs"]
mod api_counters_test;
