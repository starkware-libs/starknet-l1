//! A block header commits to the sum of its transactions' gas. Today the node charges a flat
//! rate per required signature.
//!
//! TODO: If signature schemes have different costs, multisig pricing needs more than the
//! threshold from account state. The threshold tells us how many keys must sign, but not
//! which schemes signed.
//!
//! The node charges [`action_gas`] for a transaction of the account design, the only kind it
//! takes. Account thresholds determine the signature charge. An action may take effect
//! immediately or pay to store a request for later execution (`docs/agents/WORKING_DESIGN.md`,
//! item 30). Without the state, [`action_least_gas`] and [`action_max_gas`] bound that gas from below
//! and above, and [`KIND_GAS_MAX`] bounds every action's.
//!
//! Gas costs and limits are provisional.

use crate::delayed_transfer::DelayedTransfer;
use crate::quantities::GasAmount;
use crate::transaction::{
    Action, Amount, MAX_RECIPIENTS, MAX_TX_BODY_BYTES, Transfer, Transfers, TxBody, total_amount,
};
use crate::{AccountPolicy, Address, MAX_SIGNATURES, RoleLists};

/// Authorization gas per entry across the sender and guardian lists. Signature length
/// does not change the charge.
pub const SIGNATURE_VERIFICATION_GAS: GasAmount = GasAmount(50_000);
/// Execution gas per balance change: the sender's debit and each recipient's credit.
pub const BALANCE_CHANGE_GAS: GasAmount = GasAmount(500);
/// Transaction-data gas per byte of the encoded body.
pub const BODY_BYTE_GAS: GasAmount = GasAmount(16);
/// State-diff gas per account record the transaction creates.
pub const RECORD_CREATE_GAS: GasAmount = GasAmount(20_000);
/// State-diff gas per byte of a new policy.
pub const POLICY_BYTE_GAS: GasAmount = GasAmount(64);

/// The most gas one block holds, `block_gas_limit`.
pub const BLOCK_GAS_LIMIT: GasAmount = GasAmount(30_000_000);

/// State-diff gas of the row a transfer that waits adds to the queue of delayed transfers
/// (`docs/agents/WORKING_DESIGN.md`, item 30). Set to the gas of creating an account record.
pub const DELAYED_ROW_GAS: GasAmount = GasAmount(20_000);

/// The weight of `delayed_transfer` (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.2): what examining
/// it costs the block that reads it as ready, and what its request pays for beside the gas of
/// being included. It is the row the request adds to the queue, a balance change per transfer,
/// and a record for each recipient the request paid to create: [`DELAYED_ROW_GAS`] and
/// [`BALANCE_CHANGE_GAS`] for one recipient that has a record, and [`RECORD_CREATE_GAS`] more
/// for one that has none. At most [`MAX_DELAYED_TRANSFER_WEIGHT`]. The request is charged it
/// ([`GasEffect::delays`]) and the release phase of a block counts it against the block's
/// limit.
pub fn delayed_transfer_weight(delayed_transfer: &DelayedTransfer) -> GasAmount {
    GasAmount(GasEffect::delays(delayed_transfer).gas())
}

/// The weight of the heaviest delayed transfer ([`delayed_transfer_weight`]):
/// [`MAX_RECIPIENTS`] transfers, each to a recipient the request paid to create. A network's
/// limit on the weight a block releases is at least this, so that every transfer can be
/// released.
pub const MAX_DELAYED_TRANSFER_WEIGHT: GasAmount = GasAmount(
    DELAYED_ROW_GAS.0 + MAX_RECIPIENTS as u64 * (BALANCE_CHANGE_GAS.0 + RECORD_CREATE_GAS.0),
);

/// The gas of the dearest [`GasEffect`]: the larger of the heaviest delayed transfer and the
/// longest policy written.
const MAX_EFFECT_GAS: GasAmount = {
    let writes = GasAmount(AccountPolicy::MAX_ENCODED_BYTES as u64 * POLICY_BYTE_GAS.0);
    if MAX_DELAYED_TRANSFER_WEIGHT.0 > writes.0 {
        MAX_DELAYED_TRANSFER_WEIGHT
    } else {
        writes
    }
};

/// The largest gas a transaction of the account design can have ([`action_gas`]):
/// the longest body, with the most signatures allowed across both roles,
/// with the dearest effect. Every such transaction is within it in every state, since every
/// field is capped. A network's block gas limit is at least it, so every transaction
/// fits a block of its own.
pub const KIND_GAS_MAX: GasAmount = GasAmount(
    MAX_SIGNATURES as u64 * SIGNATURE_VERIFICATION_GAS.0
        + MAX_TX_BODY_BYTES as u64 * BODY_BYTE_GAS.0
        + BALANCE_CHANGE_GAS.0
        + MAX_EFFECT_GAS.0,
);
const _: () = assert!(
    KIND_GAS_MAX.0 <= BLOCK_GAS_LIMIT.0,
    "a maximal transaction of the account design fits a block"
);

// The gas of a transaction of the account design is summed in a `u64` from counts held in
// narrower types: a signature count in a `u16`, the counts of a list of transfers in a `u8`,
// and the bytes of a body or of a policy in a `u16`. Every cap fits its type, so each count
// is exact; and even at the widest values of the types, whatever the caps, the terms of the gas
// table sum to a `u64`, so no sum below overflows.
const _: () = assert!(
    MAX_RECIPIENTS <= u8::MAX as usize,
    "the counts of a list of transfers fit a u8"
);
const _: () = assert!(
    AccountPolicy::MAX_ENCODED_BYTES <= u16::MAX as usize,
    "the length of a policy fits a u16"
);
const _: () = assert!(
    MAX_TX_BODY_BYTES <= u16::MAX as usize,
    "the length of every body of the account design fits a u16"
);
const _: () = assert!(
    u16::MAX as u128
        * (SIGNATURE_VERIFICATION_GAS.0 + BODY_BYTE_GAS.0 + 2 * POLICY_BYTE_GAS.0) as u128
        + u8::MAX as u128 * (BALANCE_CHANGE_GAS.0 + RECORD_CREATE_GAS.0) as u128
        + (BALANCE_CHANGE_GAS.0 + DELAYED_ROW_GAS.0) as u128
        <= u64::MAX as u128,
    "the gas of the widest counts the types hold fits a u64"
);

/// Counts recipients without a record. Valid transfers name each address once.
pub fn num_new_recipients(
    transfers: &[Transfer],
    mut record_exists: impl FnMut(&Address) -> bool,
) -> usize {
    transfers
        .iter()
        .filter(|transfer| !record_exists(&transfer.recipient))
        .count()
}

/// The number of signatures charged. Authorization enforces the exact role counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumRequiredSignatures(u16);

/// Charge for each verified key in both role lists.
pub fn num_required_signatures<T>(keys: &RoleLists<T>) -> NumRequiredSignatures {
    NumRequiredSignatures(
        u16::try_from(keys.sender().len() + keys.guardian().len())
            .expect("two bounded role lists fit a u16"),
    )
}

/// The gas effect of one action at its point in the block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GasEffect(Effect);

impl GasEffect {
    /// Nothing beyond what every transaction pays for: an alert.
    pub const NOTHING: Self = Self(Effect::Nothing);

    /// A transfer that waits: the effect of adding `delayed_transfer` to the queue, which is
    /// its weight ([`delayed_transfer_weight`]). The request pays now for the block that
    /// releases the row, which charges nothing.
    pub fn delays(delayed_transfer: &DelayedTransfer) -> Self {
        Self::delays_counts(
            delayed_transfer.transfers().len(),
            usize::from(delayed_transfer.num_records_paid_for()),
        )
    }

    /// A transfer that waits and pays for a record for every recipient: the dearest
    /// effect `transfers` can have.
    fn delays_every_new_recipient(transfers: &Transfers) -> Self {
        Self::delays_counts(transfers.len(), transfers.len())
    }

    /// A row of the queue that holds `num_transfers` transfers, of which the request pays for
    /// `num_records_paid_for` records. Both are counts of one list of transfers.
    fn delays_counts(num_transfers: usize, num_records_paid_for: usize) -> Self {
        let narrow =
            |count: usize| u8::try_from(count).expect("at most MAX_RECIPIENTS, which fits a u8");
        Self(Effect::DelaysTransfers {
            num_transfers: narrow(num_transfers),
            num_records_paid_for: narrow(num_records_paid_for),
        })
    }

    /// A transfer that pays in its block: the effect of paying `transfers` in
    /// a state where `record_exists` says which addresses have an account record. A credit per
    /// transfer, of which those to a recipient with no record create it.
    pub fn pays(transfers: &Transfers, record_exists: impl FnMut(&Address) -> bool) -> Self {
        // A list holds at most `MAX_RECIPIENTS` transfers, and creates at most one record for
        // each.
        let narrow =
            |count: usize| u8::try_from(count).expect("at most MAX_RECIPIENTS, which fits a u8");
        Self(Effect::PaysTransfers {
            num_transfers: narrow(transfers.len()),
            num_created_records: narrow(num_new_recipients(transfers.as_slice(), record_exists)),
        })
    }

    /// A policy change: the effect of writing a pending change that gives `policy` when
    /// it is in force.
    pub fn writes(policy: &AccountPolicy) -> Self {
        Self::writes_bytes(policy.encoded_len())
    }

    fn writes_bytes(len: usize) -> Self {
        Self(Effect::WritesPolicy {
            num_policy_bytes: u16::try_from(len).expect(
                "a policy encodes to at most AccountPolicy::MAX_ENCODED_BYTES, which fits a u16",
            ),
        })
    }

    /// The gas the effect adds to what every transaction pays for.
    fn gas(self) -> u64 {
        match self.0 {
            Effect::Nothing => 0,
            Effect::DelaysTransfers {
                num_transfers,
                num_records_paid_for,
            } => {
                DELAYED_ROW_GAS.0
                    + u64::from(num_transfers) * BALANCE_CHANGE_GAS.0
                    + u64::from(num_records_paid_for) * RECORD_CREATE_GAS.0
            }
            Effect::PaysTransfers {
                num_transfers,
                num_created_records,
            } => {
                u64::from(num_transfers) * BALANCE_CHANGE_GAS.0
                    + u64::from(num_created_records) * RECORD_CREATE_GAS.0
            }
            Effect::WritesPolicy { num_policy_bytes } => {
                u64::from(num_policy_bytes) * POLICY_BYTE_GAS.0
            }
        }
    }
}

/// The cases of a [`GasEffect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    Nothing,
    /// A row of the queue holds `num_transfers` transfers, of which the request pays for
    /// `num_records_paid_for` records.
    DelaysTransfers {
        num_transfers: u8,
        num_records_paid_for: u8,
    },
    /// `num_transfers` credits, of which `num_created_records` create their recipient's
    /// record.
    PaysTransfers {
        num_transfers: u8,
        num_created_records: u8,
    },
    /// The changed policy, of `num_policy_bytes` encoded bytes, is written.
    WritesPolicy {
        num_policy_bytes: u16,
    },
}

/// Gas for `body` with the signature count from [`num_required_signatures`] and the
/// [`GasEffect`] determined by the block state. At most [`KIND_GAS_MAX`].
pub fn action_gas(
    body: &TxBody,
    num_signatures: NumRequiredSignatures,
    effect: GasEffect,
) -> GasAmount {
    let num_body_bytes = u16::try_from(body.encoded_len())
        .expect("a transaction body encodes to at most MAX_TX_BODY_BYTES, which fits a u16");
    GasAmount(base_gas(num_signatures.0, num_body_bytes) + effect.gas())
}

/// What every transaction of the account design pays for: `num_signatures` signature
/// verifications, the `num_body_bytes` of its encoded body, and the balance change of the
/// account that pays its fee.
fn base_gas(num_signatures: u16, num_body_bytes: u16) -> u64 {
    u64::from(num_signatures) * SIGNATURE_VERIFICATION_GAS.0
        + u64::from(num_body_bytes) * BODY_BYTE_GAS.0
        + BALANCE_CHANGE_GAS.0
}

/// A valid action needs at least one signature. Even a delayed transfer
/// costs at least the gas of immediate credits to existing accounts.
pub fn action_least_gas(body: &TxBody) -> GasAmount {
    let effect = match &body.action {
        Action::Transfer { transfers, .. } => GasEffect::pays(transfers, |_| true),
        Action::ChangePolicy {
            proposed_policy: policy,
            ..
        } => GasEffect::writes(policy),
        Action::Alert { .. } => GasEffect::NOTHING,
    };
    action_gas(body, NumRequiredSignatures(1), effect)
}

/// Upper bound for this body and signer count, including the cost of
/// queuing a payment to previously unknown recipients.
pub fn action_max_gas(body: &TxBody, num_signatures: NumRequiredSignatures) -> GasAmount {
    let effect = match &body.action {
        Action::Transfer { transfers, .. } => GasEffect::delays_every_new_recipient(transfers),
        Action::ChangePolicy {
            proposed_policy: policy,
            ..
        } => GasEffect::writes(policy),
        Action::Alert { .. } => GasEffect::NOTHING,
    };
    action_gas(body, num_signatures, effect)
}

/// Budget for the largest fee and the full principal. The wallet wants a
/// delayed payment to succeed at release even though inclusion only costs its fee.
/// Returns `None` if the maximum fee, total principal or their sum overflows `u128`.
pub fn action_max_cost(body: &TxBody, gas: GasAmount) -> Option<Amount> {
    let fees = gas.checked_mul(body.price)?;
    match &body.action {
        Action::Transfer { transfers, .. } => total_amount(transfers.as_slice())?.checked_add(fees),
        Action::ChangePolicy { .. } | Action::Alert { .. } => Some(fees),
    }
}

#[cfg(test)]
#[path = "gas_test.rs"]
mod gas_test;
