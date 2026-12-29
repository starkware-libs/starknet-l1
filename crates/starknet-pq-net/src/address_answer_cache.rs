//! The answer a node gives the peers that ask it for addresses, kept for about a day (design
//! §1.5), after Bitcoin Core's cache of its `addr` responses (`CConnman::GetAddresses`). A
//! peer is answered once per connection, and may connect as often as it likes: answered
//! with a new choice each time, it would read the whole book a share at a time, and tell
//! from the last-seen times that change between its readings which addresses the node is
//! connected to. With one answer for all who ask within its time, it reads that answer.

use std::time::{Duration, Instant};

use starknet_pq_discovery::SeenAddress;

/// The least time an answer is kept: Bitcoin Core's 21 hours.
const MIN_ANSWER_LIFETIME: Duration = Duration::from_secs(21 * 60 * 60);
/// A time below this, in seconds, chosen at random, is added to the least: Bitcoin Core's 6
/// hours. A peer cannot tell from one answer when the next is chosen.
const ANSWER_LIFETIME_SPREAD_SECS: u64 = 6 * 60 * 60;

/// An answer and when its time is up.
#[derive(Debug, PartialEq, Eq)]
struct KeptAnswer {
    addresses: Vec<SeenAddress>,
    /// From when the answer is no longer given.
    expires_at: Instant,
}

/// The answer a node keeps for the peers that ask it for addresses, if it keeps one. Without
/// a clock: the caller gives the time.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AddressAnswerCache {
    kept_answer: Option<KeptAnswer>,
}

impl AddressAnswerCache {
    /// The answer kept at `now`, or `None` if none is kept or its time is up: the caller
    /// then chooses one and has it kept ([`Self::keep`]).
    pub(crate) fn answer_at(&self, now: Instant) -> Option<&[SeenAddress]> {
        self.kept_answer
            .as_ref()
            .filter(|kept| now < kept.expires_at)
            .map(|kept| kept.addresses.as_slice())
    }

    /// Keeps `addresses` as the answer from `now`, in place of the one kept, for
    /// [`MIN_ANSWER_LIFETIME`] and the time below [`ANSWER_LIFETIME_SPREAD_SECS`] that
    /// `random` gives. An empty answer is not kept: it tells nothing of the book, and a node
    /// asked before it heard of enough addresses to tell any would tell none for a day.
    pub(crate) fn keep(&mut self, addresses: Vec<SeenAddress>, now: Instant, random: u64) {
        let lifetime = MIN_ANSWER_LIFETIME
            .checked_add(Duration::from_secs(random % ANSWER_LIFETIME_SPREAD_SECS))
            .expect("21 hours and a time below 6 hours");
        self.kept_answer = (!addresses.is_empty()).then(|| KeptAnswer {
            addresses,
            // A local timer: a time that cannot be represented is now, and the answer is
            // not kept.
            expires_at: now.checked_add(lifetime).unwrap_or(now),
        });
    }
}

#[cfg(test)]
#[path = "address_answer_cache_test.rs"]
mod address_answer_cache_test;
