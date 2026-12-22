//! Action decisions for configurable policies (ACCOUNT_TX_DESIGN.md, "Policy execution").
//! Compute the writes without touching balances, nonces or the queue. Commit them only
//! after the gas, price and balance checks succeed.

use core::fmt;

use crate::transaction::total_amount;
use crate::{
    AccountPolicyState, Action, Address, AlertTransitionError, Amount, CancelCount, Delay,
    DelayedTransfer, MAX_BLOCK_TIMESTAMP, PolicyChangeError, PolicyRef, PublicKey, RoleLists,
    SchemeSet, SignatureScheme, SignerError, TxBody, WatcherState, due,
};

/// What the action does at inclusion. The fee is separate for every action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedAction {
    /// Debit the sender and pay the recipients now.
    Pay { total: Amount },
    /// Insert the request into the delayed queue without reserving the principal.
    Queue {
        /// Earliest release timestamp in Unix seconds.
        release_time: u64,
        /// The sender's accepted change count at inclusion. A later change cancels this request.
        cancel_count: CancelCount,
    },
    /// Store the full policy row, including any pending proposal.
    ChangePolicy(Box<AccountPolicyState>),
    /// Store the sender's new level and raise history together.
    Alert(WatcherState),
}

impl PreparedAction {
    /// Principal required at admission and inclusion under the configurable policy.
    /// A queued transfer pays only the fee until the release phase attempts payment.
    pub const fn amount_due_now(&self) -> Amount {
        match self {
            Self::Pay { total } => *total,
            Self::Queue { .. } | Self::ChangePolicy(_) | Self::Alert(_) => Amount(0),
        }
    }
}

/// Why an action cannot be applied at this block position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationError {
    /// The block timestamp in Unix seconds exceeds the protocol bound.
    InvalidTimestamp { timestamp: u64 },
    /// The committed keys do not authorize the action.
    Signers(SignerError),
    /// A policy change still blocks outgoing transfers.
    PendingChange,
    /// The payment total exceeds the maximum amount.
    AmountOverflow,
    /// The replacement or its schedule is invalid.
    ChangePolicy(PolicyChangeError),
    /// The requested alert transition is invalid.
    Alert(AlertTransitionError),
}

impl fmt::Display for PreparationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTimestamp { timestamp } => {
                write!(formatter, "invalid block timestamp {timestamp}")
            }
            Self::Signers(error) => error.fmt(formatter),
            Self::PendingChange => {
                formatter.write_str("a pending policy change blocks outgoing transfers")
            }
            Self::AmountOverflow => formatter.write_str("transfer amounts overflow"),
            Self::ChangePolicy(error) => error.fmt(formatter),
            Self::Alert(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for PreparationError {}

/// Authorize a checked body and its verified keys at the given block timestamp in Unix
/// seconds. Read accounts and watchers from one snapshot, including earlier writes in
/// this block. Absent accounts use the initial policy. Absent watchers are idle.
/// A watcher opts into alerts through its own policy threshold. Configurable policies
/// may name any watcher address without a network whitelist.
///
/// # Errors
///
/// Rejects invalid timestamps, ineligible signers, blocked or overflowing transfers,
/// forbidden replacements and invalid alert transitions.
pub fn prepare_action<'a, 'w>(
    body: &TxBody,
    signers: &RoleLists<PublicKey>,
    timestamp: u64,
    mut account: impl FnMut(Address) -> Option<&'a AccountPolicyState>,
    mut watcher: impl FnMut(Address) -> &'w WatcherState,
    enabled: SchemeSet,
    unsafe_schemes: &[SignatureScheme],
) -> Result<PreparedAction, PreparationError> {
    if timestamp > MAX_BLOCK_TIMESTAMP {
        return Err(PreparationError::InvalidTimestamp { timestamp });
    }
    let current = account(body.sender);
    let sender = current.map(|row| row.in_force(timestamp, |id| watcher(id).history()));
    let active = sender.map_or(PolicyRef::Initial, |view| PolicyRef::Stored(view.active));
    let base_delay = body
        .authorize(
            signers,
            |address| {
                if address == body.sender {
                    return active;
                }
                account(address).map_or(PolicyRef::Initial, |row| {
                    PolicyRef::Stored(row.in_force(timestamp, |id| watcher(id).history()).active)
                })
            },
            enabled,
            unsafe_schemes,
        )
        .map_err(PreparationError::Signers)?;

    match &body.action {
        Action::Transfer { transfers, .. } => {
            if sender.is_some_and(|view| view.pending.is_some()) {
                return Err(PreparationError::PendingChange);
            }
            let total =
                total_amount(transfers.as_slice()).ok_or(PreparationError::AmountOverflow)?;
            let wait = base_delay.max(active.watcher_delay(watcher));
            if wait == Delay::Zero {
                return Ok(PreparedAction::Pay { total });
            }
            Ok(PreparedAction::Queue {
                release_time: due(timestamp, wait.seconds()),
                cancel_count: current.map_or(CancelCount(0), AccountPolicyState::cancel_count),
            })
        }
        Action::ChangePolicy {
            triplet_index: index,
            proposed_policy: proposal,
        } => AccountPolicyState::request(current, proposal.clone(), *index, timestamp, watcher)
            .map(Box::new)
            .map(PreparedAction::ChangePolicy)
            .map_err(PreparationError::ChangePolicy),
        Action::Alert { level } => {
            let mut next = watcher(body.sender).clone();
            next.transition(*level, timestamp)
                .map_err(PreparationError::Alert)?;
            Ok(PreparedAction::Alert(next))
        }
    }
}

/// Decision for a due entry before checking the sender's available balance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseDecision {
    /// A later policy request canceled the transfer. Discard it without payment.
    Canceled,
    /// Requeue at the original request time plus the longest current watcher duration.
    Reschedule {
        /// New release timestamp in Unix seconds.
        release_time: u64,
    },
    /// No further wait applies. Pay only if the sender can cover the entire transfer.
    AttemptPayment,
}

/// Call only for a queue entry whose scheduled time has arrived. The queue already
/// enforces the signed base delay and all prior extensions. A new alert can only
/// extend the wait, measured from the original request. Every policy change cancels
/// older requests, so the original policy is still active for a surviving entry.
pub fn release_decision<'w>(
    request: &DelayedTransfer,
    sender: &AccountPolicyState,
    timestamp: u64,
    mut watcher: impl FnMut(Address) -> &'w WatcherState,
) -> ReleaseDecision {
    if request.cancel_count() != sender.cancel_count() {
        return ReleaseDecision::Canceled;
    }
    let policy = sender.in_force(timestamp, |id| watcher(id).history());
    let wait = PolicyRef::Stored(policy.active).watcher_delay(watcher);
    let release_time = due(request.requested_at(), wait.seconds());
    if release_time > timestamp {
        ReleaseDecision::Reschedule { release_time }
    } else {
        ReleaseDecision::AttemptPayment
    }
}

#[cfg(test)]
#[path = "policy_execution_test.rs"]
mod policy_execution_test;
