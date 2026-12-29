//! One execution path for the pool, production and replay. Validate the body and
//! nonce, authorize the verified signer lists under the policies at this block
//! position, then charge gas and apply the prepared action. Roll back every
//! table together on failure. See ACCOUNT_TX_DESIGN.md, part 1.

use starknet_pq_ledger_core::transaction::total_amount;
use starknet_pq_ledger_core::{
    Action, Amount, BalanceError, ChainId, Delay, DelayParams, DelayedTransfer, FeeParams,
    GasAmount, MAX_BLOCK_TIMESTAMP, Nonce, PolicyRef, PreparationError, PreparedAction, PublicKey,
    RoleLists, SignatureScheme, Transfer, Transfers, TxBody, TxBodyError, WatcherRows,
    balance_after, inclusion_gas, num_new_recipients, prepare_action,
};

use crate::block_state::BlockState;
pub use crate::broken_invariant::{BrokenInvariant, DelayedQueueError};
use crate::storage::StateStorage;

/// Verified signer lists in the exact order committed by the block.
pub type Signers = RoleLists<PublicKey>;

/// What a network fixes for the execution of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionParams {
    /// Chain ID included in the signing hash. It is absent from the encoded body.
    pub chain_id: ChainId,
    /// The schemes that a key signs with only if each of its slots has one of them
    /// ([`Upgrade::unsafe_schemes`](crate::upgrades::Upgrade::unsafe_schemes)).
    pub unsafe_schemes: &'static [SignatureScheme],
    /// Network bounds on the price per gas.
    pub fee_params: FeeParams,
    /// Release budget per block.
    pub delay_params: DelayParams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxFailure {
    Body(TxBodyError),
    Nonce { expected: Nonce, found: Nonce },
    BrokenInvariant(BrokenInvariant),
    Preparation(PreparationError),
    PriceAboveMaximum,
    TimestampPastBound { timestamp: u64 },
    PriceBelowMinimum,
    Balance,
    DelayedFeeCapExceeded,
    CancelCountOverflow,
    Overflow,
}

impl From<TxBodyError> for TxFailure {
    fn from(error: TxBodyError) -> Self {
        Self::Body(error)
    }
}

impl From<BrokenInvariant> for TxFailure {
    fn from(invariant: BrokenInvariant) -> Self {
        Self::BrokenInvariant(invariant)
    }
}

impl From<BalanceError> for TxFailure {
    fn from(error: BalanceError) -> Self {
        match error {
            BalanceError::NotCovered => Self::Balance,
            BalanceError::Overflow => Self::Overflow,
        }
    }
}

/// The gas, fee and delays of an executed transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxOutcome {
    /// Its gas, in the state it executed against.
    pub gas: GasAmount,
    /// Full fee paid to the block's reward address.
    pub fee: Amount,
    /// The selected triplet's delay before watcher extensions. Zero for alerts.
    pub base_delay: Delay,
    /// The initial deadline in Unix seconds, only for a transfer queued by this action.
    pub release_time: Option<u64>,
}

/// The sum of the amounts of a delayed transfer's `transfers`, which its request found to fit a
/// `u128`: a sum that does not is the state breaking its own rule.
pub(crate) fn delayed_total_of(transfers: &Transfers) -> Result<Amount, TxFailure> {
    total_amount(transfers.as_slice()).ok_or(BrokenInvariant::DelayedAmountsOverflow.into())
}

/// Credits each recipient of `transfers` its amount, creating the record of one that has
/// none. The amounts come out of their sender's balance, so a balance they overflow is the
/// state breaking its own rule ([`BrokenInvariant::CreditOverflow`]).
pub(crate) fn pay(
    state: &mut BlockState<'_, impl StateStorage>,
    transfers: &Transfers,
) -> Result<(), TxFailure> {
    for &Transfer { recipient, amount } in transfers.as_slice() {
        let mut account = state.account(recipient);
        account.balance = account
            .balance
            .checked_add(amount)
            .ok_or(BrokenInvariant::CreditOverflow { recipient })?;
        state.set_account(recipient, account);
    }
    Ok(())
}

/// Whether a block may be stamped `now`, in seconds since the Unix epoch: at most
/// [`MAX_BLOCK_TIMESTAMP`]. Checked where a timestamp enters execution, the release phase
/// and a transaction checked at the head, so that every `due` of it fits a `u64`.
pub(crate) const fn check_block_timestamp(now: u64) -> Result<(), TxFailure> {
    if now > MAX_BLOCK_TIMESTAMP {
        return Err(TxFailure::TimestampPastBound { timestamp: now });
    }
    Ok(())
}

pub(crate) fn check_body(fee_params: FeeParams, body: &TxBody) -> Result<(), TxFailure> {
    body.check()?;
    if body.price < fee_params.min_price() {
        return Err(TxFailure::PriceBelowMinimum);
    }
    if !matches!(body.action, Action::Alert { .. }) && body.price > fee_params.max_price() {
        return Err(TxFailure::PriceAboveMaximum);
    }
    Ok(())
}

/// Executes the action with `body`, signed by `signers`, against `state` in a block whose
/// timestamp is `now`, in seconds since the Unix epoch, and returns what it took. On a failure
/// `state` is as it was before.
pub(crate) fn execute_tx(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
    body: &TxBody,
    signers: &Signers,
) -> Result<TxOutcome, TxFailure> {
    check_block_timestamp(now)?;
    // Nothing is written before the checks of the body on its own.
    check_body(params.fee_params, body)?;
    state.checkpoint();
    let outcome = execute_action(state, params, now, body, signers);
    if outcome.is_err() {
        state.rollback();
    }
    outcome
}

fn execute_action(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
    body: &TxBody,
    signers: &Signers,
) -> Result<TxOutcome, TxFailure> {
    let mut sender = state.account(body.sender);
    if body.nonce != sender.nonce {
        return Err(TxFailure::Nonce {
            expected: sender.nonce,
            found: body.nonce,
        });
    }
    let row = state.account_policy_state(body.sender);
    let mut watchers = WatcherRows::default();
    let active = row.as_ref().map_or(PolicyRef::Initial, |policy| {
        let in_force = watchers.in_force(policy, now, |id| state.watcher(id).clone());
        PolicyRef::Stored(in_force.active)
    });
    let is_alert = matches!(body.action, Action::Alert { .. });
    if !is_alert {
        watchers.read_missing(active.watchers(), |id| state.watcher(id).clone());
    }
    // This only selects rows to load. Authorization below rejects a missing triplet.
    let guardian = if let Some(address) = active.guardian()
        && let Ok(Some(rule)) = body.action.policy_action().triplet(active)
        && rule.guardian_required()
    {
        state.account_policy_state(address)
    } else {
        None
    };
    if let Some(policy) = &guardian {
        watchers.read_missing(policy.activation_watchers(now), |id| {
            state.watcher(id).clone()
        });
    }
    // The rows read so far are the ones charged for: those that decide the sender's policy
    // in force and the guardian's and, unless the action is an alert, those of the sender's
    // policy. An alert reads its sender's own row instead, which the alert's own charge covers.
    let num_watchers = watchers.num_rows();
    if is_alert {
        watchers.read_missing(&[body.sender], |id| state.watcher(id).clone());
    }
    let (prepared, base_delay) = prepare_action(
        body,
        signers,
        now,
        |id| {
            if id == body.sender {
                row.as_ref()
            } else {
                guardian.as_ref()
            }
        },
        |id| watchers.row(id),
        params.unsafe_schemes,
    )
    .map_err(TxFailure::Preparation)?;
    let num_new_recipients = match &body.action {
        Action::Transfer { transfers, .. } => {
            num_new_recipients(transfers.as_slice(), |id| state.account_exists(*id))
        }
        Action::ChangePolicy { .. } | Action::Alert { .. } => 0,
    };
    let gas = inclusion_gas::calculate(
        body,
        signers,
        inclusion_gas::InclusionGasContext {
            active_policy: active,
            num_watchers,
            num_new_recipients,
            delayed: matches!(prepared, PreparedAction::Queue { .. }),
        },
    )
    .expect(
        "only listed recipients and the distinct watchers of the resolved policies are counted",
    );
    let fee = gas.checked_mul(body.price).ok_or(TxFailure::Overflow)?;
    sender.nonce = Nonce(sender.nonce.checked_add(1).ok_or(TxFailure::Overflow)?);
    sender.balance = balance_after(sender.balance, prepared.amount_due_now(), fee)?;
    let release_time = match prepared {
        PreparedAction::Pay { .. } => {
            let Action::Transfer { transfers, .. } = &body.action else {
                unreachable!("only a transfer can prepare an immediate payment")
            };
            pay(state, transfers)?;
            None
        }
        PreparedAction::Queue { release_time } => {
            let Action::Transfer { transfers, .. } = &body.action else {
                unreachable!("only a transfer can enter the queue")
            };
            let PolicyRef::Stored(policy) = active else {
                unreachable!("the initial policy delays no transfer");
            };
            sender.waiting_fees = sender
                .waiting_fees
                .checked_add(fee)
                .filter(|total| *total <= policy.delayed_fee_cap())
                .ok_or(TxFailure::DelayedFeeCapExceeded)?;
            let request = DelayedTransfer::new(
                body.tx_hash(params.chain_id),
                body.sender,
                now,
                sender.cancel_count,
                fee,
                u8::try_from(num_new_recipients).expect("bounded recipient count"),
                transfers.clone(),
            )
            .expect("checked timestamp and at most one new record per recipient");
            state
                .push_delayed_transfer(release_time, request)
                .map_err(BrokenInvariant::DelayedQueue)?;
            Some(release_time)
        }
        PreparedAction::ChangePolicy(policy) => {
            if matches!(
                body.action,
                Action::ChangePolicy {
                    stop_actions: true,
                    ..
                }
            ) {
                // The rows of the transfers that wait carry the count as it was, and their
                // fees stop counting toward the cap.
                sender.cancel_count = sender
                    .cancel_count
                    .checked_next()
                    .ok_or(TxFailure::CancelCountOverflow)?;
                sender.waiting_fees = Amount(0);
            }
            state.set_account_policy_state(body.sender, Some(*policy));
            None
        }
        PreparedAction::Alert(watcher) => {
            state.set_watcher(body.sender, watcher);
            None
        }
    };
    // No action wrote the sender's record above: `TxBody::check` refuses a transfer to the sender.
    state.set_account(body.sender, sender);
    Ok(TxOutcome {
        gas,
        fee,
        base_delay,
        release_time,
    })
}

#[cfg(test)]
#[path = "tx_execution_test.rs"]
mod tx_execution_test;
