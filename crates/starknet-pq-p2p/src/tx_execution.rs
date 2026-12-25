//! One execution path for the pool, production and replay. Validate the body and
//! nonce, authorize the verified signer lists under the policies at this block
//! position, then charge gas and apply the prepared action. Roll back every
//! table together on failure. See ACCOUNT_TX_DESIGN.md, part 1.

use std::collections::{HashMap, HashSet};

use starknet_pq_ledger_core::transaction::total_amount;
use starknet_pq_ledger_core::{
    AccountPolicyState, Action, Address, Amount, BalanceError, ChainId, Delay, DelayParams,
    DelayedTransfer, FeeParams, GasAmount, MAX_BLOCK_TIMESTAMP, Nonce, PolicyRef, PreparationError,
    PreparedAction, PublicKey, RoleLists, SchemeSet, SignatureScheme, Transfers, TxBody,
    TxBodyError, WatcherState, balance_after, inclusion_gas, num_new_recipients, prepare_action,
};

use crate::authorization_record::SignerKeys;
use crate::block_state::BlockState;
pub use crate::broken_invariant::{BrokenInvariant, DelayedQueueError};
use crate::storage::StateStorage;

/// Verified signer lists in the exact order committed by the block.
pub type Signers = RoleLists<PublicKey>;

/// The keys that signed a transaction that executed.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ResolvedSigners {
    /// The keys as bits under the policies in force at the transaction's point in its block:
    /// the account's for the owner's, its guardian's for the custodian's.
    pub signer_keys: SignerKeys,
}

/// What a network fixes for the execution of a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionParams {
    /// Chain ID included in the signing hash. It is absent from the encoded body.
    pub chain_id: ChainId,
    /// Signature schemes enabled for key selection and policy validation.
    pub signature_schemes: SchemeSet,
    /// The schemes that a key signs with only if each of its enabled slots has one of them
    /// ([`Upgrade::unsafe_schemes`](crate::upgrades::Upgrade::unsafe_schemes)).
    pub unsafe_schemes: &'static [SignatureScheme],
    /// Network bounds on the price per gas.
    pub fee_params: FeeParams,
    /// Release budget per block.
    pub delay_params: DelayParams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxFailure {
    DisabledScheme,
    Body(TxBodyError),
    Nonce { expected: Nonce, found: Nonce },
    BrokenInvariant(BrokenInvariant),
    Preparation(PreparationError),
    PriceAboveMaximum,
    TimestampPastBound { timestamp: u64 },
    PriceBelowMinimum,
    Balance,
    DelayedFeeCapExceeded,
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
/// none.
pub(crate) fn pay(
    state: &mut BlockState<'_, impl StateStorage>,
    transfers: &Transfers,
) -> Result<(), TxFailure> {
    for transfer in transfers.as_slice() {
        let mut recipient = state.account(transfer.recipient);
        recipient.balance = recipient
            .balance
            .checked_add(transfer.amount)
            .ok_or(TxFailure::Overflow)?;
        state.set_account(transfer.recipient, recipient);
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

pub(crate) fn check_body(
    enabled: SchemeSet,
    fee_params: FeeParams,
    body: &TxBody,
) -> Result<(), TxFailure> {
    body.check(enabled)?;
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
    execute_signed_tx(state, params, now, body, signers).map(|(outcome, _)| outcome)
}

/// [`execute_tx`], which also returns the keys that signed, as the policies in force at the
/// transaction's point name them.
pub(crate) fn execute_signed_tx(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
    body: &TxBody,
    signers: &Signers,
) -> Result<(TxOutcome, ResolvedSigners), TxFailure> {
    // Nothing is written before the checks of the body on its own.
    check_body(params.signature_schemes, params.fee_params, body)?;
    state.checkpoint();
    let outcome = execute_action(state, params, now, body, signers);
    if outcome.is_err() {
        state.rollback();
    }
    outcome
}

fn load_activation_watchers(
    state: &mut BlockState<'_, impl StateStorage>,
    policy: &AccountPolicyState,
    now: u64,
    watchers: &mut HashMap<Address, WatcherState>,
) {
    for &address in policy.activation_watchers(now) {
        load_watcher(state, address, watchers);
    }
}

fn load_watcher(
    state: &mut BlockState<'_, impl StateStorage>,
    address: Address,
    watchers: &mut HashMap<Address, WatcherState>,
) {
    watchers
        .entry(address)
        .or_insert_with(|| state.watcher(address).clone());
}

// Count the histories consulted by policy resolution, independently of any prefetch.
fn policy_in_force<'a>(
    policy: Option<&'a AccountPolicyState>,
    now: u64,
    watchers: &HashMap<Address, WatcherState>,
    charged: &mut HashSet<Address>,
) -> PolicyRef<'a> {
    let Some(policy) = policy else {
        return PolicyRef::Initial;
    };
    let view = policy.in_force(now, |id| {
        charged.insert(id);
        watchers[&id].history()
    });
    PolicyRef::Stored(view.active)
}

fn execute_action(
    state: &mut BlockState<'_, impl StateStorage>,
    params: &ExecutionParams,
    now: u64,
    body: &TxBody,
    signers: &Signers,
) -> Result<(TxOutcome, ResolvedSigners), TxFailure> {
    let mut sender = state.account(body.sender);
    if body.nonce != sender.nonce {
        return Err(TxFailure::Nonce {
            expected: sender.nonce,
            found: body.nonce,
        });
    }
    let row = state.account_policy_state(body.sender);
    let mut watchers = HashMap::new();
    if let Some(policy) = &row {
        load_activation_watchers(state, policy, now, &mut watchers);
    }
    let mut charged_watchers = HashSet::new();
    let active = policy_in_force(row.as_ref(), now, &watchers, &mut charged_watchers);
    if matches!(body.action, Action::Alert { .. }) {
        load_watcher(state, body.sender, &mut watchers);
    } else {
        for &address in active.watchers() {
            load_watcher(state, address, &mut watchers);
            charged_watchers.insert(address);
        }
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
        load_activation_watchers(state, policy, now, &mut watchers);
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
        |id| &watchers[&id],
        params.signature_schemes,
        params.unsafe_schemes,
    )
    .map_err(TxFailure::Preparation)?;
    let guardian_policy = policy_in_force(guardian.as_ref(), now, &watchers, &mut charged_watchers);
    let resolved = ResolvedSigners {
        signer_keys: SignerKeys::for_signers(signers, active, guardian_policy),
    };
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
            num_watchers: charged_watchers.len(),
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
        PreparedAction::Queue {
            release_time,
            cancel_count,
        } => {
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
                cancel_count,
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
            sender.waiting_fees = Amount(0);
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
    Ok((
        TxOutcome {
            gas,
            fee,
            base_delay,
            release_time,
        },
        resolved,
    ))
}

#[cfg(test)]
#[path = "tx_execution_test.rs"]
mod tx_execution_test;
