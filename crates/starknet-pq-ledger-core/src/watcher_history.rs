//! Bounded watcher history for lazy activation (ACCOUNT_TX_DESIGN.md, “Watcher history”).

use crate::{
    AlertTransitionError, BoundedVec, Decode, DecodeError, Delay, Encode, Reader, WatcherAlert,
};

/// Up to 168 increases in completed runs plus seven in the last run.
/// See ACCOUNT_TX_DESIGN.md, “Watcher history”.
pub const MAX_WATCHER_HISTORY: u16 = 175;

/// Strict increases retained for one watcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatcherHistory(BoundedVec<WatcherAlert, MAX_WATCHER_HISTORY>);

impl WatcherHistory {
    /// Apply an authorized change at block `timestamp` (Unix seconds). Store the
    /// returned level and the updated history in the same block overlay.
    /// Prune raises strictly older than two weeks on every successful change,
    /// keeping the last raise while a lowered alert remains active.
    /// Only a raise appends. An error leaves the history intact.
    ///
    /// # Errors
    ///
    /// Rejects an invalid transition, an increase inconsistent with the last
    /// recorded increase, or a history that would exceed the retained bound.
    pub fn transition(
        &mut self,
        current: Option<WatcherAlert>,
        level: Delay,
        timestamp: u64,
    ) -> Result<Option<WatcherAlert>, AlertTransitionError> {
        let next = WatcherAlert::transition(current, level, timestamp)?;
        let increase =
            next.filter(|alert| alert.level() > current.map_or(Delay::Zero, WatcherAlert::level));
        let entries = self.increases();
        if let Some(raise) = increase
            && entries
                .last()
                .is_some_and(|previous| !can_follow(*previous, raise))
        {
            return Err(AlertTransitionError::InconsistentHistory { timestamp, level });
        }

        // A lowered alert needs its last raise as evidence when WatcherState decodes.
        let prune_candidates = match (increase, next, entries) {
            (None, Some(_), [earlier_raises @ .., _]) => earlier_raises,
            _ => entries,
        };
        // The inclusive window starts at epoch zero during the first two weeks.
        let cutoff = timestamp.saturating_sub(Delay::TwoWeeks.seconds());
        let first = prune_candidates.partition_point(|entry| entry.level_set_at() < cutoff);
        if first > 0 || increase.is_some() {
            let retained_raises = entries[first..].iter().copied().chain(increase).collect();
            self.0 = BoundedVec::new(retained_raises).map_err(AlertTransitionError::HistoryFull)?;
        }
        Ok(next)
    }

    /// The increases in block order, including repeated timestamps.
    pub fn increases(&self) -> &[WatcherAlert] {
        self.0.as_slice()
    }
}

impl Default for WatcherHistory {
    fn default() -> Self {
        Self(BoundedVec::new(Vec::new()).expect("an empty history fits the bound"))
    }
}

impl Encode for WatcherHistory {
    fn encode_to(&self, out: &mut Vec<u8>) {
        self.0.encode_to(out);
    }
}

impl Decode for WatcherHistory {
    fn decode_from(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let history = Self(BoundedVec::decode_named(reader, "WatcherHistory")?);
        let entries = history.increases();
        if !entries.windows(2).all(|pair| can_follow(pair[0], pair[1])) {
            return Err(DecodeError::Invalid {
                type_name: "WatcherHistory",
                reason: "increases must follow block order and respect the previous hold",
            });
        }
        if let (Some(first), Some(last)) = (entries.first(), entries.last())
            && last.level_set_at().abs_diff(first.level_set_at()) > Delay::TwoWeeks.seconds()
        {
            return Err(DecodeError::Invalid {
                type_name: "WatcherHistory",
                reason: "increases span more than fourteen days",
            });
        }
        Ok(history)
    }
}

/// An equal or lower raise requires a preceding clear or decrease.
fn can_follow(previous: WatcherAlert, next: WatcherAlert) -> bool {
    next.level_set_at() >= previous.level_set_at()
        && (next.level() > previous.level()
            || next.level_set_at() >= previous.lowering_allowed_at())
}

#[cfg(test)]
#[path = "watcher_history_test.rs"]
mod watcher_history_test;
