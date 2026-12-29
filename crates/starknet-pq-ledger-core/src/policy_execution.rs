//! Action decisions for configurable policies (ACCOUNT_TX_DESIGN.md, "Policy execution").
//! Compute the writes without touching balances, nonces or the queue. Commit them only
//! after the gas, price and balance checks succeed.

use core::fmt;
use std::collections::HashMap;

use crate::inclusion_gas::{WATCHER_READ, times};
use crate::transaction::{MAX_RECIPIENTS, total_amount};
use crate::{
    AccountPolicyState, Action, Address, AlertTransitionError, Amount, CancelCount, Delay,
    DelayedTransfer, GasAmount, MAX_BLOCK_TIMESTAMP, MAX_WATCHERS, PolicyChangeError, PolicyRef,
    PublicKey, RoleLists, SignatureScheme, SignerError, TokenId, TxBody, WatcherState, due,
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
    /// A pending policy change that cancels transfers still blocks outgoing ones.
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
            Self::PendingChange => formatter
                .write_str("a pending policy change that cancels transfers blocks outgoing ones"),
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
/// Returns the action and its base delay before watcher extensions.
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
    unsafe_schemes: &[SignatureScheme],
) -> Result<(PreparedAction, Delay), PreparationError> {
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
            unsafe_schemes,
        )
        .map_err(PreparationError::Signers)?;

    let prepared = match &body.action {
        Action::Transfer {
            token_id: TokenId::Strk,
            transfers,
            ..
        } => {
            if sender.is_some_and(|view| {
                view.pending
                    .is_some_and(|(change, _)| change.stop_actions())
            }) {
                return Err(PreparationError::PendingChange);
            }
            let total =
                total_amount(transfers.as_slice()).ok_or(PreparationError::AmountOverflow)?;
            let wait = base_delay.max(active.watcher_delay(|id| watcher(id).current()));
            if wait == Delay::Zero {
                PreparedAction::Pay { total }
            } else {
                PreparedAction::Queue {
                    release_time: due(timestamp, wait.seconds()),
                }
            }
        }
        Action::ChangePolicy {
            triplet_index: index,
            stop_actions,
            proposed_policy: proposal,
        } => AccountPolicyState::request(
            current,
            proposal.clone(),
            *index,
            *stop_actions,
            timestamp,
            watcher,
        )
        .map(Box::new)
        .map(PreparedAction::ChangePolicy)
        .map_err(PreparationError::ChangePolicy)?,
        Action::Alert { level } => {
            let mut next = watcher(body.sender).clone();
            next.transition(*level, timestamp)
                .map_err(PreparationError::Alert)?;
            PreparedAction::Alert(next)
        }
    };
    Ok((prepared, base_delay))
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

/// Work for examining a due transfer, even when canceled or rescheduled.
const EXAMINATION: GasAmount = GasAmount(10_000);
/// Work per listed recipient when the row leaves the queue permanently.
const FINAL_RECIPIENT: GasAmount = GasAmount(3_000);

/// Enough release gas for any one transfer: all its recipients, and all the watchers of two
/// policies, the one that authorized a pending change and the one in force.
pub const MAX_RELEASE_GAS: GasAmount = GasAmount(
    EXAMINATION.0
        + 2 * MAX_WATCHERS as u64 * WATCHER_READ.0
        + MAX_RECIPIENTS as u64 * FINAL_RECIPIENT.0,
);

/// Decide a due `request` of a sender whose account record holds `sender_cancel_count` and
/// whose policy row is `sender_policy`, and return the remaining release gas (account design
/// §4.2). The transfer is released under the policy in force at `timestamp`, the block's
/// timestamp in Unix seconds: a change that did not cancel it may still wait.
/// Call only once the queue deadline arrives. The queue enforces the signed delay
/// and any prior extensions.
/// `watcher` reads a watcher's row, and each row is read once, after the budget covered it.
/// Return `None` if `budget` cannot cover a final outcome: before any watcher is read if it
/// cannot cover the histories that decide the policy in force, and otherwise before the other
/// watchers of that policy are read.
/// A reschedule leaves the recipient allowance available to the next request.
pub fn release_decision(
    request: &DelayedTransfer,
    sender_cancel_count: CancelCount,
    sender_policy: &AccountPolicyState,
    timestamp: u64,
    budget: GasAmount,
    mut watcher: impl FnMut(Address) -> WatcherState,
) -> Option<(ReleaseDecision, GasAmount)> {
    let budget_after_examination = budget.checked_sub(EXAMINATION)?;
    let recipients_gas = times(FINAL_RECIPIENT, request.transfers().len());
    if request.cancel_count() != sender_cancel_count {
        let budget_left = budget_after_examination.checked_sub(recipients_gas)?;
        return Some((ReleaseDecision::Canceled, budget_left));
    }
    let history_watchers = sender_policy.activation_watchers(timestamp);
    let budget_after_histories =
        budget_after_examination.checked_sub(times(WATCHER_READ, history_watchers.len()))?;
    // As at inclusion: the rows that decide the policy in force, then the rest of its own.
    let mut rows: HashMap<Address, WatcherState> = history_watchers
        .iter()
        .map(|&id| (id, watcher(id)))
        .collect();
    let in_force = sender_policy.in_force(timestamp, |id| {
        rows.get(&id)
            .expect("the policy in force is decided by the histories of the activation watchers")
            .history()
    });
    let policy = PolicyRef::Stored(in_force.active);
    let unread_watchers: Vec<Address> = policy
        .watchers()
        .iter()
        .copied()
        .filter(|id| !rows.contains_key(id))
        .collect();
    let budget_after_watchers =
        budget_after_histories.checked_sub(times(WATCHER_READ, unread_watchers.len()))?;
    let budget_after_payment = budget_after_watchers.checked_sub(recipients_gas)?;
    rows.extend(unread_watchers.into_iter().map(|id| (id, watcher(id))));
    let wait = policy.watcher_delay(|id| {
        rows.get(&id)
            .expect("every watcher of the policy in force is read before its level is asked")
            .current()
    });
    let release_time = due(request.requested_at(), wait.seconds());
    if release_time > timestamp {
        Some((
            ReleaseDecision::Reschedule { release_time },
            budget_after_watchers,
        ))
    } else {
        Some((ReleaseDecision::AttemptPayment, budget_after_payment))
    }
}

#[cfg(test)]
#[path = "policy_execution_test.rs"]
mod policy_execution_test;
