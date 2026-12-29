//! The release phase of a block (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.1 and 4.2): what a
//! block does with the queue of delayed transfers before its first transaction.
//!
//! The phase is a function of the state the block's parent left and of the block's timestamp:
//! nothing in the block's body is for it. It reads the rows of the queue in order while they
//! are ready and fit its budget, and each row it examines is released, rescheduled or
//! dropped. The final outcomes, in order, are what the header's `release_commitment` commits to
//! ([`crate::release_outcome`]). The sender pays only at inclusion.

use starknet_pq_ledger_core::{DelayedTransferKey, ReleaseDecision, release_decision};

use crate::block_state::BlockState;
use crate::release_outcome::{ReleaseEffect, ReleaseListEntry};
use crate::storage::StateStorage;
use crate::tx_execution::{
    BrokenInvariant, ExecutionParams, TxFailure, check_block_timestamp, delayed_total_of, pay,
};

/// The least key: the head of the queue is the first row at or after it.
pub(crate) const LEAST_KEY: DelayedTransferKey = DelayedTransferKey {
    release_time: 0,
    sequence_number: 0,
};

/// Processes due transfers in queue order at Unix second `now`, before new transactions.
/// Stops at the first row that exceeds the remaining release budget. Returns the outcomes
/// in order, including postponements.
///
/// # Errors
///
/// An invalid timestamp, inconsistent state or balance overflow invalidates the block.
/// Discard `state` on error.
pub(crate) fn run_release_phase(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
) -> Result<Vec<ReleaseListEntry>, TxFailure> {
    check_block_timestamp(now)?;
    let mut budget = params.delay_params.block_release_gas_limit();
    let mut releases = Vec::new();
    // The phase is the first to write to the queue in a block, and the walk needs none of its
    // writes: it passes the successor of the key it read last, so it comes to no row it
    // deleted, and a row it reschedules is written above `now`, where the walk stops.
    let mut next_key = Some(LEAST_KEY);
    while let Some((key, delayed_transfer)) =
        next_key.and_then(|from| state.first_delayed_transfer_at_head(from))
    {
        if key.release_time > now {
            break;
        }
        next_key = key.successor();
        let tx_hash = delayed_transfer.tx_hash();
        let sender_address = delayed_transfer.sender();
        let policy_state = state
            .account_policy_state(sender_address)
            .ok_or(BrokenInvariant::DelayedTransferSenderHasNoPolicy { tx_hash })?;
        let mut sender = state.account(sender_address);
        // Read as another count, a lost record's 0 would cancel the transfer.
        if delayed_transfer.cancel_count().0 > sender.cancel_count.0 {
            return Err(BrokenInvariant::CancelCountAboveSender { tx_hash }.into());
        }
        let Some((decision, budget_left)) = release_decision(
            &delayed_transfer,
            sender.cancel_count,
            &policy_state,
            now,
            budget,
            |id| state.watcher(id).clone(),
        ) else {
            break;
        };
        budget = budget_left;
        state
            .delete_delayed_transfer(key)
            .map_err(BrokenInvariant::DelayedQueue)?;
        let effect = match decision {
            ReleaseDecision::Canceled => ReleaseEffect::DroppedCanceled,
            ReleaseDecision::Reschedule {
                release_time: release_point,
            } => {
                state
                    .push_delayed_transfer(release_point, delayed_transfer)
                    .map_err(BrokenInvariant::DelayedQueue)?;
                ReleaseEffect::Rescheduled {
                    release_time: release_point,
                }
            }
            ReleaseDecision::AttemptPayment => {
                let total = delayed_total_of(delayed_transfer.transfers())?;
                // A cancel already set the sum to zero, and a reschedule leaves the fee in it.
                sender.waiting_fees = sender
                    .waiting_fees
                    .checked_sub(delayed_transfer.fee())
                    .ok_or(BrokenInvariant::WaitingFeesBelowTransferFee { tx_hash })?;
                match sender.balance.checked_sub(total) {
                    Some(balance_left) => {
                        sender.balance = balance_left;
                        state.set_account(sender_address, sender);
                        pay(state, delayed_transfer.transfers())?;
                        ReleaseEffect::Released
                    }
                    // Nothing is paid, not a part.
                    None => {
                        state.set_account(sender_address, sender);
                        ReleaseEffect::DroppedInsufficientFunds
                    }
                }
            }
        };
        releases.push(ReleaseListEntry { tx_hash, effect });
    }
    Ok(releases)
}

#[cfg(test)]
#[path = "release_phase_test.rs"]
mod release_phase_test;
