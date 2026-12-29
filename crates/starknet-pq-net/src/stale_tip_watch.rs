//! What a node does when its chain's tip stays the same for long (design §1.1), after Bitcoin
//! Core's `CheckForStaleTipAndEvictPeers`. A node whose outbound peers all withhold blocks
//! sees no sign of it but that: so it opens one more outbound connection to an address of its
//! book, and then closes the outbound connection to an address of its book that least
//! recently brought it a block, which is the new one unless that one brought a block the
//! others did not. A peer the node was given may take the extra slot before the book does:
//! its connection is never the one closed, so one to an address of the book is.

use std::cmp::Reverse;
use std::time::{Duration, Instant};

use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::units::PeerId;

/// The tip of the node's chain and when it last changed, with the time of the next check of
/// whether it is stale. Without a clock: the caller gives the time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StaleTipWatch {
    tip: BlockHash,
    /// When the watch first saw `tip`.
    tip_seen_at: Instant,
    next_check_at: Instant,
}

impl StaleTipWatch {
    /// A watch that starts at `now` on `tip` and first checks it at `first_check_at`.
    pub(crate) const fn new(tip: BlockHash, now: Instant, first_check_at: Instant) -> Self {
        Self {
            tip,
            tip_seen_at: now,
            next_check_at: first_check_at,
        }
    }

    /// Records the tip of the node's chain at `now`. Any other tip than the last counts as a
    /// change, a reorg to a block seen before included.
    pub(crate) fn observe(&mut self, tip: BlockHash, now: Instant) {
        if tip != self.tip {
            self.tip = tip;
            self.tip_seen_at = now;
        }
    }

    /// Whether the tip is stale at `now`, or `None` if no check is due: one is every
    /// `check_interval`. The tip is stale if it has been the same for longer than
    /// `stale_after` and not `has_header_backed_sync`: a node that holds a header it checked
    /// whose block it has not stored knows of a longer chain already.
    pub(crate) fn check_when_due(
        &mut self,
        now: Instant,
        stale_after: Duration,
        check_interval: Duration,
        has_header_backed_sync: bool,
    ) -> Option<bool> {
        if now < self.next_check_at {
            return None;
        }
        // A local timer: a time that cannot be represented is now.
        self.next_check_at = now.checked_add(check_interval).unwrap_or(now);
        Some(
            !has_header_backed_sync
                && now.saturating_duration_since(self.tip_seen_at) > stale_after,
        )
    }
}

/// An outbound connection that carries everything, to an address the address book chose,
/// with what decides whether it is the one closed when the node has one too many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExtraOutboundCandidate {
    /// The peer's number: a connection made later has a higher one.
    pub(crate) peer: PeerId,
    /// When the peer last sent a block that the node connected, if it did.
    pub(crate) last_novel_block: Option<Instant>,
}

/// The peer among `candidates` whose connection a node with one outbound connection too many
/// closes, or `None` if there are none: the one that least recently sent a block the node
/// connected, one that sent none before any that did, and of equals the one connected last.
pub(crate) fn least_useful_outbound(candidates: &[ExtraOutboundCandidate]) -> Option<PeerId> {
    candidates
        .iter()
        .min_by_key(|candidate| (candidate.last_novel_block, Reverse(candidate.peer)))
        .map(|candidate| candidate.peer)
}

#[cfg(test)]
#[path = "stale_tip_watch_test.rs"]
mod stale_tip_watch_test;
