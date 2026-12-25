//! Bad points per IP address (design §4.8). The score is the ban list: an address at
//! [`REFUSAL_SCORE`] or more is refused, and halving the scores is the only expiry.

use std::collections::BTreeMap;
use std::net::IpAddr;

/// An address at this score is refused new connections, and a connection whose own minor
/// faults reach it is disconnected.
pub const REFUSAL_SCORE: u8 = 3;
/// How often every score is halved, rounding down.
pub const HALVING_INTERVAL_SECS: u64 = 60;

/// Data that correct software never sends, whatever its state or timing.
pub const INVALID_DATA_POINTS: u8 = 16;
/// A missed deadline, or a peer this node cannot work with.
pub const DISCONNECT_POINTS: u8 = 3;
/// A fault that an honest peer commits now and then.
pub const MINOR_FAULT_POINTS: u8 = 1;

/// The scores, none of them zero. All are halved together, so no entry keeps a time.
#[derive(Debug)]
pub struct PeerScores {
    scores: BTreeMap<IpAddr, u8>,
    /// Seconds since the Unix epoch at which the scores are next halved.
    next_halving: u64,
}

impl PeerScores {
    /// The table of the `stored` scores, without those of zero. It is first halved
    /// [`HALVING_INTERVAL_SECS`] after `now`, in seconds since the Unix epoch.
    pub fn new(stored: impl IntoIterator<Item = (IpAddr, u8)>, now: u64) -> Self {
        Self {
            scores: stored.into_iter().filter(|(_, score)| *score > 0).collect(),
            next_halving: now.saturating_add(HALVING_INTERVAL_SECS),
        }
    }

    /// Applies the halvings due by `now`. Returns each address whose score changed with its
    /// new score; one at zero is no longer in the table.
    #[must_use]
    pub fn halve_due(&mut self, now: u64) -> Vec<(IpAddr, u8)> {
        let halvings = self.halvings_due(now);
        if halvings == 0 {
            return Vec::new();
        }
        self.next_halving = self
            .next_halving
            .saturating_add(halvings.saturating_mul(HALVING_INTERVAL_SECS));
        let changed = self
            .scores
            .iter_mut()
            .map(|(ip, score)| {
                *score = halved(*score, halvings);
                (*ip, *score)
            })
            .collect();
        self.scores.retain(|_, score| *score > 0);
        changed
    }

    /// Adds `points` to the score of `ip` and returns the new score. The halvings due at the
    /// time of the fault must have been applied first ([`Self::halve_due`]).
    pub fn add(&mut self, ip: IpAddr, points: u8) -> u8 {
        let score = self.scores.entry(ip).or_insert(0);
        // Saturating is the safe side of a local bound: the address stays refused.
        *score = score.saturating_add(points);
        *score
    }

    /// The score of `ip` at `now`, in seconds since the Unix epoch: the halvings due by then
    /// are counted and not applied. Zero for an address the table does not hold.
    pub fn score(&self, ip: IpAddr, now: u64) -> u8 {
        let score = self.scores.get(&ip).copied().unwrap_or(0);
        halved(score, self.halvings_due(now))
    }

    /// The first second at which `ip` is no longer refused, or `None` if it is not refused
    /// at `now`.
    pub fn refused_until(&self, ip: IpAddr, now: u64) -> Option<u64> {
        let score = self.score(ip, now);
        if score < REFUSAL_SCORE {
            return None;
        }
        let mut halvings = 1;
        while halved(score, halvings) >= REFUSAL_SCORE {
            halvings += 1;
        }
        let halvings_from_next = self.halvings_due(now) + halvings - 1;
        Some(
            self.next_halving
                .saturating_add(halvings_from_next.saturating_mul(HALVING_INTERVAL_SECS)),
        )
    }

    /// The number of entries, as of the last halving applied.
    pub fn len(&self) -> usize {
        self.scores.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scores.is_empty()
    }

    /// How many halvings are due by `now` and not yet applied.
    pub fn halvings_due(&self, now: u64) -> u64 {
        now.checked_sub(self.next_halving)
            .map_or(0, |late| late / HALVING_INTERVAL_SECS + 1)
    }
}

/// `score` divided by 2 `times` times, rounding down each time.
pub fn halved(score: u8, times: u64) -> u8 {
    u32::try_from(times)
        .ok()
        .and_then(|times| score.checked_shr(times))
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "peer_score_test.rs"]
mod peer_score_test;
