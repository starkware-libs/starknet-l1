//! An account's policy in force and the change pending on it, as `spq_getAccount` gives them.
//! Both take the JSON of `starknet-pq-ledger-core`'s policy; the policy in force is `null` while
//! the account is on the network's initial policy.

use serde::Serialize;
use starknet_pq_ledger_core::{AccountPolicy, Address, PolicyRef, TripletIndex, due};
use starknet_pq_p2p::node::PolicyStateAtHead;

use crate::decimal_u64::DecimalU64;

/// Policy state of an account at the requested head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PolicyStateResult {
    /// Policy applied at the head; `None` while the account is on the network's initial policy,
    /// which no row stores.
    pub in_force: Option<AccountPolicy>,
    /// When history is read, all watchers of this account's authorizing policy in order,
    /// including idle ones. Otherwise empty. Read the guardian's own policy state separately.
    pub history_watchers: Vec<Address>,
    /// Proposed replacement, if a change is pending.
    pub pending_change: Option<PendingChangeResult>,
}

impl From<&PolicyStateAtHead> for PolicyStateResult {
    fn from(policy_state: &PolicyStateAtHead) -> Self {
        let active = policy_state
            .active
            .as_ref()
            .map_or(PolicyRef::Initial, PolicyRef::Stored);
        Self {
            in_force: policy_state.active.clone(),
            history_watchers: policy_state.history_watchers.clone(),
            pending_change: policy_state.pending.as_ref().map(|(change, deadline)| {
                let triplet_index = change.triplet_index();
                let base =
                    active.change_policy_triplets()[usize::from(triplet_index.get())].delay();
                PendingChangeResult {
                    triplet_index,
                    stop_actions: change.stop_actions(),
                    proposed_policy: change.proposal().clone(),
                    requested_at: DecimalU64(change.requested_at()),
                    own_due_at: DecimalU64(due(change.requested_at(), base.seconds())),
                    expected_activation_at: DecimalU64(*deadline),
                }
            }),
        }
    }
}

/// A proposed policy awaiting activation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PendingChangeResult {
    /// Zero-based change row in the active policy.
    pub triplet_index: TripletIndex,
    /// Whether the change canceled the account's waiting transfers and refuses its new ones
    /// while it is pending.
    pub stop_actions: bool,
    /// Complete replacement policy.
    pub proposed_policy: AccountPolicy,
    /// Inclusion time in Unix seconds.
    pub requested_at: DecimalU64,
    /// Base deadline in Unix seconds before watcher delays.
    pub own_due_at: DecimalU64,
    /// Expected activation in Unix seconds given the alerts at the head.
    pub expected_activation_at: DecimalU64,
}

#[cfg(test)]
#[path = "policy_state_result_test.rs"]
mod policy_state_result_test;
