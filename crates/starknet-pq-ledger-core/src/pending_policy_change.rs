//! Timing and replacement for authorized changes of a configurable policy. See
//! `docs/agents/ACCOUNT_TX_DESIGN.md`, “Replacing a pending policy”.

use core::fmt;

use crate::{
    AccountPolicy, Address, Decode, DecodeError, Delay, Encode, MAX_BLOCK_TIMESTAMP, PolicyRef,
    Reader, TripletIndex, WatcherHistory, due, read_block_timestamp,
};

/// Minimum spacing between accepted requests with the same base delay.
const EQUAL_DELAY_SPACING_SECS: u64 = 300;

/// A complete proposal and its timing snapshot. No copy of the base delay is stored.
/// Encode the full proposed policy, the one-byte triplet index, one byte that is 1 if the
/// change cancels transfers and 0 if not, the request time in Unix seconds as a little-endian
/// u64 and the one-byte initial delay tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPolicyChange {
    proposal: AccountPolicy,
    triplet_index: TripletIndex,
    stop_actions: bool,
    requested_at: u64,
    initial_effective_delay: Delay,
}

impl PendingPolicyChange {
    /// Schedule an authorized proposal. The caller checks the proposal for the account
    /// and supplies only a still-pending request, including one held by a watcher.
    /// Both indices refer to the policy in force. `stop_actions` is the flag the
    /// request signed. `watcher_delay` is the longest active level among that policy's
    /// watchers, or zero.
    ///
    /// # Errors
    ///
    /// Rejects an absent row, invalid time or watcher level, a replacement that would
    /// lift the stop of `pending`, a longer base delay, or equal priority before the
    /// spacing interval has elapsed. The existing proposal is never mutated.
    pub fn schedule(
        active: PolicyRef<'_>,
        pending: Option<&Self>,
        proposal: AccountPolicy,
        triplet_index: TripletIndex,
        stop_actions: bool,
        requested_at: u64,
        watcher_delay: Delay,
    ) -> Result<Self, PolicyChangeError> {
        if requested_at > MAX_BLOCK_TIMESTAMP
            || pending.is_some_and(|old| requested_at < old.requested_at)
        {
            return Err(PolicyChangeError::InvalidTimestamp { requested_at });
        }
        if !watcher_delay.is_alert_level() {
            return Err(PolicyChangeError::InvalidWatcherDelay { watcher_delay });
        }
        let base_delay = change_delay(active, triplet_index)?;
        if let Some(old) = pending {
            // A stop defends against the keys of the policy in force, which also authorize
            // a replacement, so a replacement cannot lift it.
            if old.stop_actions && !stop_actions {
                return Err(PolicyChangeError::StopActionsRequired);
            }
            let previous = change_delay(active, old.triplet_index)?;
            if base_delay > previous {
                return Err(PolicyChangeError::LongerDelay {
                    previous,
                    proposed: base_delay,
                });
            }
            if base_delay == previous {
                let allowed_at = due(old.requested_at, EQUAL_DELAY_SPACING_SECS);
                if requested_at < allowed_at {
                    return Err(PolicyChangeError::TooEarly { allowed_at });
                }
            }
        }
        Ok(Self {
            proposal,
            triplet_index,
            stop_actions,
            requested_at,
            initial_effective_delay: base_delay.max(watcher_delay),
        })
    }

    /// Move the proposal into storage when this change takes effect immediately.
    pub(crate) fn into_proposal(self) -> AccountPolicy {
        self.proposal
    }

    /// Decode in the context of the policy that authorized this row. A pending
    /// proposal has a positive delay. Any excess over the base must be a level
    /// that a watcher of the stored policy could have set.
    pub(crate) fn decode_for(
        reader: &mut Reader<'_>,
        active: PolicyRef<'_>,
    ) -> Result<Self, DecodeError> {
        let proposal = AccountPolicy::decode_from(reader)?;
        let triplet_index = TripletIndex::decode_from(reader)?;
        let stop_actions = reader.read_bool("PendingPolicyChange.stop_actions")?;
        let requested_at = read_block_timestamp(reader, "PendingPolicyChange.requested_at")?;
        let initial_effective_delay = Delay::decode_from(reader)?;
        let base = change_delay(active, triplet_index).map_err(|_| DecodeError::Invalid {
            type_name: "PendingPolicyChange",
            reason: "missing change triplet in the stored policy",
        })?;
        if initial_effective_delay == Delay::Zero
            || initial_effective_delay < base
            || (initial_effective_delay > base
                && (active.watchers().is_empty() || !initial_effective_delay.is_alert_level()))
        {
            return Err(DecodeError::Invalid {
                type_name: "PendingPolicyChange",
                reason: "impossible initial delay for the selected triplet and watchers",
            });
        }
        Ok(Self {
            proposal,
            triplet_index,
            stop_actions,
            requested_at,
            initial_effective_delay,
        })
    }

    /// The complete policy that will take effect.
    pub fn proposal(&self) -> &AccountPolicy {
        &self.proposal
    }

    /// Signed index into the authorizing policy's change list.
    pub const fn triplet_index(&self) -> TripletIndex {
        self.triplet_index
    }

    /// Whether the change canceled the account's transfers that waited when it was requested,
    /// and refuses new ones until it is in force.
    pub const fn stop_actions(&self) -> bool {
        self.stop_actions
    }

    /// Timestamp of the inclusion block, in Unix seconds.
    pub const fn requested_at(&self) -> u64 {
        self.requested_at
    }

    /// The longer of the base delay and watcher delay at inclusion.
    pub const fn initial_effective_delay(&self) -> Delay {
        self.initial_effective_delay
    }

    /// Deadline before later watcher increases, in Unix seconds.
    pub const fn initial_deadline(&self) -> u64 {
        due(self.requested_at, self.initial_effective_delay.seconds())
    }

    /// Whether a raise could still affect the deadline at block `timestamp` in Unix seconds.
    pub(crate) fn needs_watcher_history(&self, timestamp: u64) -> bool {
        self.initial_effective_delay() > Delay::Zero
            && self.initial_effective_delay() < Delay::TwoWeeks
            && timestamp < due(self.requested_at(), Delay::TwoWeeks.seconds())
    }

    /// The expected deadline in Unix seconds at block `timestamp`, or `None` once in force.
    /// Use the authorizing policy and its watcher histories at that point. Include
    /// increases already visible in the request block. Later increases can
    /// extend a wait only before the deadline in force when they happened.
    pub fn pending_deadline<'a>(
        &self,
        timestamp: u64,
        active: PolicyRef<'_>,
        mut history: impl FnMut(Address) -> &'a WatcherHistory,
    ) -> Option<u64> {
        let mut deadline = self.initial_deadline();
        if !self.needs_watcher_history(timestamp) {
            return (timestamp < deadline).then_some(deadline);
        }

        let requested_at = self.requested_at();
        // At most six bounded rows. Equal timestamps commute because a raise
        // only increases the remaining wait.
        let mut increases: Vec<_> = active
            .watchers()
            .iter()
            .flat_map(|&address| history(address).increases())
            .filter(|entry| (requested_at..=timestamp).contains(&entry.level_set_at()))
            .collect();
        increases.sort_unstable_by_key(|entry| entry.level_set_at());
        for entry in increases {
            if entry.level_set_at() >= deadline {
                break;
            }
            let extended = due(requested_at, entry.level().seconds());
            deadline = deadline.max(extended);
        }
        (timestamp < deadline).then_some(deadline)
    }
}

impl Encode for PendingPolicyChange {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.proposal.encode_to(out);
        self.triplet_index.encode_to(out);
        out.push(u8::from(self.stop_actions));
        self.requested_at.encode_to(out);
        self.initial_effective_delay.encode_to(out);
    }
}

/// Look up the original rule even when the proposal changes the list.
fn change_delay(active: PolicyRef<'_>, index: TripletIndex) -> Result<Delay, PolicyChangeError> {
    let rows = active.change_policy_triplets();
    rows.get(usize::from(index.get()))
        .map(|row| row.delay())
        .ok_or(PolicyChangeError::MissingTriplet {
            index: index.get(),
            num_rows: rows.len(),
        })
}

/// Why scheduling a change failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyChangeError {
    /// Outside the block timestamp range or earlier than the pending request.
    InvalidTimestamp { requested_at: u64 },
    /// The supplied delay cannot be imposed by a watcher.
    InvalidWatcherDelay { watcher_delay: Delay },
    /// The active change list does not contain this index.
    MissingTriplet { index: u8, num_rows: usize },
    /// The new row requires a longer base delay.
    LongerDelay { previous: Delay, proposed: Delay },
    /// Equal-delay replacements must wait until this Unix second.
    TooEarly { allowed_at: u64 },
    /// The pending change stops actions, and its replacement must stop them too.
    StopActionsRequired,
}

impl fmt::Display for PolicyChangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTimestamp { requested_at } => {
                write!(formatter, "invalid change timestamp {requested_at}")
            }
            Self::InvalidWatcherDelay { watcher_delay } => {
                write!(formatter, "invalid watcher delay {watcher_delay:?}")
            }
            Self::MissingTriplet { index, num_rows } => write!(
                formatter,
                "change index {index} out of range for {num_rows} rows"
            ),
            Self::LongerDelay { previous, proposed } => write!(
                formatter,
                "change delay {proposed:?} exceeds pending delay {previous:?}"
            ),
            Self::TooEarly { allowed_at } => write!(
                formatter,
                "cannot replace an equal delay before {allowed_at}"
            ),
            Self::StopActionsRequired => formatter
                .write_str("the replacement of a pending change that stops actions must stop them"),
        }
    }
}

impl std::error::Error for PolicyChangeError {}

#[cfg(test)]
#[path = "pending_policy_change_test.rs"]
mod pending_policy_change_test;
