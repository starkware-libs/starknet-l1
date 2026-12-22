//! Full policy rows for configurable accounts. See ACCOUNT_TX_DESIGN.md, “Policy storage”.

use crate::{
    AccountPolicy, Address, Decode, DecodeError, Delay, Encode, PendingPolicyChange,
    PolicyChangeError, PolicyRef, Reader, TripletIndex, WatcherHistory, WatcherState,
    decode_option_with, encode_option,
};

/// Number of accepted policy changes since the initial account. A delayed
/// transfer records this count to detect a later cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CancelCount(pub u64);

impl CancelCount {
    fn next(self) -> Result<Self, PolicyChangeError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(PolicyChangeError::CancelCountOverflow)
    }
}

impl Encode for CancelCount {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for CancelCount {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        reader.read_u64().map(Self)
    }
}

/// An initial account has no row, even after transfers. Its first change takes
/// effect immediately. Only subsequent requests can leave a pending proposal.
/// Encode the full stored policy, the little-endian u64 cancellation count,
/// then one byte (0 for none, 1 followed by the pending change otherwise).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountPolicyState {
    stored: AccountPolicy,
    cancel_count: CancelCount,
    pending: Option<PendingPolicyChange>,
}

impl AccountPolicyState {
    /// Build the new row for an authorized and network-checked proposal. Resolve
    /// the previous change first. Every accepted request cancels earlier transfers.
    /// `requested_at` is the inclusion block's timestamp in Unix seconds.
    /// The watcher lookup uses the same block position for history and current level.
    ///
    /// # Errors
    ///
    /// Rejects an invalid schedule, a disallowed replacement or a cancellation count overflow.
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
        let cancel_count = current.map_or(CancelCount(0), Self::cancel_count).next()?;
        if request.initial_effective_delay() == Delay::Zero {
            return Ok(Self {
                stored: request.into_proposal(),
                cancel_count,
                pending: None,
            });
        }
        let stored = resolved
            .expect("the initial policy has a zero delay and no watchers")
            .active
            .clone();
        Ok(Self {
            stored,
            cancel_count,
            pending: Some(request),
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
                .as_ref()
                .map_or(&self.stored, PendingPolicyChange::proposal),
        )
    }

    /// Number of accepted policy changes, including pending ones.
    pub const fn cancel_count(&self) -> CancelCount {
        self.cancel_count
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
        if let Some(request) = &self.pending {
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
        self.cancel_count.encode_to(out);
        encode_option(self.pending.as_ref(), out);
    }
}

impl Decode for AccountPolicyState {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let stored = AccountPolicy::decode_from(reader)?;
        let cancel_count = CancelCount::decode_from(reader)?;
        let pending = decode_option_with(reader, "AccountPolicyState.pending", |reader| {
            PendingPolicyChange::decode_for(reader, PolicyRef::Stored(&stored))
        })?;
        if cancel_count == CancelCount(0) || (cancel_count == CancelCount(1) && pending.is_some()) {
            return Err(DecodeError::Invalid {
                type_name: "AccountPolicyState",
                reason: "the first change is immediate and every change increments the cancellation count",
            });
        }
        Ok(Self {
            stored,
            cancel_count,
            pending,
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
