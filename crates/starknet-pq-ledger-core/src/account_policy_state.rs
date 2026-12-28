//! Full policy rows for configurable accounts. See ACCOUNT_TX_DESIGN.md, “Policy storage”.

use crate::{
    AccountPolicy, Address, Decode, DecodeError, Delay, Encode, PendingPolicyChange,
    PolicyChangeError, PolicyRef, Reader, TripletIndex, WatcherHistory, WatcherState,
    decode_option_with, encode_option,
};

/// An initial account has no row, even after transfers. Its first change takes
/// effect immediately. Only subsequent requests can leave a pending proposal.
/// Encode the full stored policy, then one byte (0 for none, 1 followed by the pending
/// change otherwise).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountPolicyState {
    stored: AccountPolicy,
    pending: Option<Box<PendingPolicyChange>>,
}

impl AccountPolicyState {
    /// Build the new row for an authorized and network-checked proposal. Resolve
    /// the previous change first.
    /// `requested_at` is the inclusion block's timestamp in Unix seconds.
    /// The watcher lookup uses the same block position for history and current level.
    ///
    /// # Errors
    ///
    /// Rejects an invalid schedule or a disallowed replacement.
    pub fn request<'a>(
        current: Option<&Self>,
        proposal: AccountPolicy,
        triplet_index: TripletIndex,
        requested_at: u64,
        mut watcher: impl FnMut(Address) -> &'a WatcherState,
    ) -> Result<Self, PolicyChangeError> {
        let resolved =
            current.map(|row| row.in_force(requested_at, |address| watcher(address).history()));
        let active = resolved.map_or(PolicyRef::Initial, |view| PolicyRef::Stored(view.active));
        let pending = resolved
            .and_then(|view| view.pending)
            .map(|(change, _)| change);
        let watcher_delay = active.watcher_delay(|id| watcher(id).current());
        let request = PendingPolicyChange::schedule(
            active,
            pending,
            proposal,
            triplet_index,
            requested_at,
            watcher_delay,
        )?;
        if request.initial_effective_delay() == Delay::Zero {
            return Ok(Self {
                stored: request.into_proposal(),
                pending: None,
            });
        }
        let stored = resolved
            .expect("the initial policy has a zero delay and no watchers")
            .active
            .clone();
        Ok(Self {
            stored,
            pending: Some(Box::new(request)),
        })
    }

    /// Watchers whose histories `in_force` needs at block `timestamp` in Unix seconds.
    pub fn activation_watchers(&self, timestamp: u64) -> &[Address] {
        if self
            .pending
            .as_ref()
            .is_some_and(|change| change.needs_watcher_history(timestamp))
        {
            PolicyRef::Stored(&self.stored).watchers()
        } else {
            &[]
        }
    }

    /// Watchers needed to resolve the stored policy and read a proposal if it just activated.
    pub fn watcher_addresses(&self) -> impl Iterator<Item = Address> + '_ {
        PolicyRef::Stored(&self.stored)
            .watchers()
            .iter()
            .copied()
            .chain(self.pending.iter().flat_map(|change| {
                PolicyRef::Stored(change.proposal())
                    .watchers()
                    .iter()
                    .copied()
            }))
    }

    /// Latest accepted policy, including a proposal that may still be waiting.
    pub(crate) fn latest_policy(&self) -> PolicyRef<'_> {
        PolicyRef::Stored(
            self.pending
                .as_deref()
                .map_or(&self.stored, PendingPolicyChange::proposal),
        )
    }

    /// Resolve the active policy and any remaining wait at this block position.
    /// `timestamp` is the block timestamp in Unix seconds.
    /// Only raises by watchers of the authorizing policy can extend a pending request.
    pub fn in_force<'a>(
        &self,
        timestamp: u64,
        history: impl FnMut(Address) -> &'a WatcherHistory,
    ) -> PolicyInForce<'_> {
        let mut active = &self.stored;
        let mut pending = None;
        if let Some(request) = self.pending.as_deref() {
            match request.pending_deadline(timestamp, PolicyRef::Stored(active), history) {
                Some(deadline) => pending = Some((request, deadline)),
                None => active = request.proposal(),
            }
        }
        PolicyInForce { active, pending }
    }
}

impl Encode for AccountPolicyState {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.stored.encode_to(out);
        encode_option(self.pending.as_deref(), out);
    }
}

impl Decode for AccountPolicyState {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let stored = AccountPolicy::decode_from(reader)?;
        let pending = decode_option_with(reader, "AccountPolicyState.pending", |reader| {
            PendingPolicyChange::decode_for(reader, PolicyRef::Stored(&stored))
        })?;
        Ok(Self {
            stored,
            pending: pending.map(Box::new),
        })
    }
}

/// The result of a lazy read. A due change has already replaced the old policy here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyInForce<'a> {
    /// Use this policy for sender, guardian and watcher permissions.
    pub active: &'a AccountPolicy,
    /// The outstanding proposal and its current expected activation time in Unix seconds.
    pub pending: Option<(&'a PendingPolicyChange, u64)>,
}

#[cfg(test)]
#[path = "account_policy_state_test.rs"]
mod account_policy_state_test;
