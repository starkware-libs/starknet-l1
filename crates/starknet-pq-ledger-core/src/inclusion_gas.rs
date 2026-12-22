//! Inclusion charges for block execution, replay and fee estimates (working design,
//! item 30). The caller authorizes the transaction and resolves its state.

use crate::{
    Action, GasAmount, MAX_WATCHERS, OverCapError, PolicyRef, PublicKey, RoleLists,
    SignatureScheme, TxBody,
};

const BODY_BYTE_GAS: GasAmount = GasAmount(16);
const SIGNATURE_BYTE: GasAmount = GasAmount(1);
const SENDER_UPDATE: GasAmount = GasAmount(1_000);
const POLICY_READ: GasAmount = GasAmount(500);
pub(crate) const WATCHER_READ: GasAmount = GasAmount(4_000);
const CREDIT: GasAmount = GasAmount(1_000);
/// Additional charge for each recipient absent at inclusion.
pub const NEW_ACCOUNT: GasAmount = GasAmount(1_000_000);
const QUEUE_REQUEST: GasAmount = GasAmount(50_000);
const QUEUE_RECIPIENT: GasAmount = GasAmount(35_000);
const FIRST_POLICY: GasAmount = GasAmount(1_000_000);
const REPLACED_BYTE: GasAmount = GasAmount(256);
const NEW_BYTE: GasAmount = GasAmount(2_048);
const ALERT: GasAmount = GasAmount(5_000);

/// Facts established by execution at the transaction's position in the block.
#[derive(Clone, Copy, Debug)]
pub struct InclusionGasContext<'a> {
    /// The sender's policy in force before a change, excluding any pending proposal.
    pub active_policy: PolicyRef<'a>,
    /// Distinct addresses needed for delay and history checks across both roles.
    /// An alert can read at most 6 watchers. A transfer or policy change can
    /// read up to 12 without a guardian signature or 18 with one.
    pub num_watchers: usize,
    /// Recipients without a record at inclusion, including for a queued transfer.
    pub num_new_recipients: usize,
    /// Whether the transfer enters the delayed queue.
    pub delayed: bool,
}

impl InclusionGasContext<'static> {
    /// An immediate action of an account on its initial policy, to recipients with records.
    pub const INITIAL: Self = Self {
        active_policy: PolicyRef::Initial,
        num_watchers: 0,
        num_new_recipients: 0,
        delayed: false,
    };
}

/// Apply the inclusion schedule in `docs/agents/GAS_PRICING.md` to an authorized
/// `body` with its ordered `signers` and resolved `context`.
/// Either full authorizations or the public keys retained in a block suffice.
///
/// # Errors
///
/// Returns [`OverCapError`] if [`InclusionGasContext::num_watchers`] exceeds
/// the limit for the action and signing roles, or if a transfer has more
/// new recipients than entries. The error reports the supplied count as
/// `len` and its limit as `cap`. Watchers are checked first.
pub fn calculate(
    body: &TxBody,
    signers: &RoleLists<impl AsRef<PublicKey>>,
    context: InclusionGasContext<'_>,
) -> Result<GasAmount, OverCapError> {
    let guardian = !signers.guardian().is_empty();
    let watchers = bounded_charge(
        WATCHER_READ,
        context.num_watchers,
        max_watchers(&body.action, guardian),
    )?;
    let action = match &body.action {
        Action::Transfer { transfers, .. } => {
            let creation =
                bounded_charge(NEW_ACCOUNT, context.num_new_recipients, transfers.len())?;
            sum([transfer_gas(transfers.len(), context.delayed), creation])
        }
        Action::ChangePolicy {
            proposed_policy, ..
        } => policy_gas(proposed_policy.encoded_len(), context.active_policy),
        Action::Alert { .. } => ALERT,
    };
    Ok(sum([signed_gas(body, signers), watchers, action]))
}

/// Bound the inclusion charge for `body` under `docs/agents/GAS_PRICING.md`
/// when all `signers` are known and the inclusion state is still unknown.
///
/// As in [`calculate`], count a guardian's policy and history only when a guardian key signs.
/// Naming a guardian or prefetching its policy does not incur a charge. Without a guardian
/// signature a transfer can consult the sender's history and active watchers at most.
pub fn upper_bound_with_signers(
    body: &TxBody,
    signers: &RoleLists<impl AsRef<PublicKey>>,
) -> GasAmount {
    sum([
        signed_gas(body, signers),
        max_state_gas(&body.action, !signers.guardian().is_empty()),
    ])
}

fn max_state_gas(action: &Action, guardian: bool) -> GasAmount {
    let extra = match action {
        Action::Transfer { transfers, .. } => sum([
            transfer_gas(transfers.len(), true),
            times(NEW_ACCOUNT, transfers.len()),
        ]),
        Action::ChangePolicy {
            proposed_policy, ..
        } => policy_gas(proposed_policy.encoded_len(), PolicyRef::Initial),
        Action::Alert { .. } => ALERT,
    };
    sum([times(WATCHER_READ, max_watchers(action, guardian)), extra])
}

fn signed_gas(body: &TxBody, signers: &RoleLists<impl AsRef<PublicKey>>) -> GasAmount {
    let signatures = signers
        .entries()
        .map(|(_, key)| signer_gas(key.as_ref().scheme()));
    sum([
        body_gas(body, !signers.guardian().is_empty()),
        sum(signatures),
    ])
}

fn body_gas(body: &TxBody, guardian: bool) -> GasAmount {
    // Each role list has a one-byte count, including an empty list.
    sum([
        times(BODY_BYTE_GAS, body.encoded_len()),
        times(BODY_BYTE_GAS, 2),
        SENDER_UPDATE,
        times(POLICY_READ, if guardian { 2 } else { 1 }),
    ])
}

fn signer_gas(scheme: SignatureScheme) -> GasAmount {
    let verification = match scheme {
        SignatureScheme::SlhBlake2s128s => GasAmount(40_000),
        SignatureScheme::SlhDsaSha2_128s => GasAmount(50_000),
        SignatureScheme::SlhBlake2s128f => GasAmount(110_000),
        SignatureScheme::SlhDsaSha2_128f => GasAmount(135_000),
    };
    // The public key carries one scheme tag. The signature has no second tag.
    sum([
        verification,
        BODY_BYTE_GAS,
        times(BODY_BYTE_GAS, scheme.public_key_bytes()),
        times(SIGNATURE_BYTE, scheme.signature_bytes()),
    ])
}

/// Maximum distinct watcher reads for this action and its signing roles.
pub(crate) fn max_watchers(action: &Action, guardian: bool) -> usize {
    // Resolving a pending change can read the old policy's watchers, then use
    // the new policy's watchers for the action's delay. Alerts skip the delay.
    // A signing guardian can add one more set for its own pending change.
    let num_policies = if matches!(action, Action::Alert { .. }) {
        1
    } else if guardian {
        3
    } else {
        2
    };
    usize::from(MAX_WATCHERS)
        .checked_mul(num_policies)
        .expect("at most three policies of six watchers")
}

fn transfer_gas(num_recipients: usize, delayed: bool) -> GasAmount {
    let credits = times(CREDIT, num_recipients);
    if delayed {
        sum([
            credits,
            QUEUE_REQUEST,
            times(QUEUE_RECIPIENT, num_recipients),
        ])
    } else {
        credits
    }
}

fn policy_gas(proposed_bytes: usize, active_policy: PolicyRef<'_>) -> GasAmount {
    let PolicyRef::Stored(policy) = active_policy else {
        return sum([FIRST_POLICY, times(NEW_BYTE, proposed_bytes)]);
    };
    let replaced = proposed_bytes.min(policy.encoded_len());
    let growth = proposed_bytes
        .checked_sub(replaced)
        .expect("replacement fits the proposal");
    sum([times(REPLACED_BYTE, replaced), times(NEW_BYTE, growth)])
}

fn bounded_charge(unit: GasAmount, len: usize, cap: usize) -> Result<GasAmount, OverCapError> {
    if len > cap {
        return Err(OverCapError { len, cap });
    }
    Ok(times(unit, len))
}

pub(crate) fn times(unit: GasAmount, count: usize) -> GasAmount {
    let count = u64::try_from(count).expect("protocol counts fit u64");
    GasAmount(
        unit.0
            .checked_mul(count)
            .expect("bounded count times its gas rate fits u64"),
    )
}

fn sum(charges: impl IntoIterator<Item = GasAmount>) -> GasAmount {
    charges
        .into_iter()
        .try_fold(GasAmount(0), GasAmount::checked_add)
        .expect("a bounded action with at most MAX_SIGNATURES fits u64")
}

#[cfg(test)]
#[path = "inclusion_gas_test.rs"]
mod inclusion_gas_test;
