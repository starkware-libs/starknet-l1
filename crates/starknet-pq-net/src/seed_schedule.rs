//! When a node asks its seeds for addresses (design §1.1), after Bitcoin Core's
//! `ThreadDNSAddressSeed`. A seed is a DNS name whose addresses are of nodes of the network:
//! it gives a node with an empty address book its first addresses, and a node whose book
//! leads it to no peers some more. A seed can name any addresses it likes, so a node asks
//! only while it must, a few seeds at a time, and files what one seed says under one source.

use std::time::{Duration, Instant};

/// The seeds a node asks at once.
pub(crate) const SEEDS_PER_QUERY: usize = 3;
/// The outbound peers of its address book with which a node asks no seed: it has found the
/// network.
pub(crate) const ENOUGH_OUTBOUND_PEERS: usize = 2;
/// The addresses a node takes of one seed's answer, as in Bitcoin Core.
pub(crate) const MAX_ADDRESSES_PER_SEED: usize = 32;
/// An address of a seed counts as last seen between this long ago and
/// [`SEEDED_AGE_SPREAD_SECS`] longer, as in Bitcoin Core (3 to 7 days): a seed says nothing
/// of when it saw the address, and one a peer saw lately is the better guess.
pub(crate) const SEEDED_MIN_AGE_SECS: u64 = 3 * 24 * 60 * 60;
pub(crate) const SEEDED_AGE_SPREAD_SECS: u64 = 4 * 24 * 60 * 60;

/// The seeds a node has yet to ask, and when it asks next. Without a clock or a resolver:
/// the caller gives the time and looks the names up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SeedSchedule {
    /// The seeds not asked yet, the next first.
    remaining: Vec<String>,
    /// How long a node whose book holds an address waits for its peers before it asks.
    wait: Duration,
    next_query_at: Instant,
    /// The seeds asked whose answers are awaited.
    num_awaited: usize,
}

impl SeedSchedule {
    /// A schedule over `seeds` that starts at `now`. The seeds are asked in their order from
    /// the one `random`, a uniformly random number, picks, so that the nodes of a network do
    /// not all ask the first.
    pub(crate) fn new(mut seeds: Vec<String>, random: u64, wait: Duration, now: Instant) -> Self {
        if let Ok(num_seeds) = u64::try_from(seeds.len())
            && let Some(first) = random.checked_rem(num_seeds)
            && let Ok(first) = usize::try_from(first)
        {
            seeds.rotate_left(first);
        }
        Self {
            remaining: seeds,
            wait,
            // A local timer: a time that cannot be represented is now.
            next_query_at: now.checked_add(wait).unwrap_or(now),
            num_awaited: 0,
        }
    }

    /// The seeds to ask at `now`, at most [`SEEDS_PER_QUERY`], or none. A node whose book
    /// is empty asks at once. One whose book holds an address first gives its peers the
    /// wait, from the start and after each query, and then asks only if it has fewer than
    /// [`ENOUGH_OUTBOUND_PEERS`] outbound peers; with that many it asks no seed again. None
    /// while an answer is awaited ([`Self::answered`]): what a seed says may be all a node
    /// needs.
    pub(crate) fn next_seeds(
        &mut self,
        now: Instant,
        is_book_empty: bool,
        num_outbound_peers: usize,
    ) -> Vec<String> {
        if self.num_awaited > 0 {
            return Vec::new();
        }
        if !is_book_empty {
            if now < self.next_query_at {
                return Vec::new();
            }
            if num_outbound_peers >= ENOUGH_OUTBOUND_PEERS {
                self.remaining.clear();
            }
        }
        let num_asked = self.remaining.len().min(SEEDS_PER_QUERY);
        let asked: Vec<String> = self.remaining.drain(..num_asked).collect();
        if !asked.is_empty() {
            self.num_awaited = asked.len();
            // A local timer: a time that cannot be represented is now.
            self.next_query_at = now.checked_add(self.wait).unwrap_or(now);
        }
        asked
    }

    /// Records that one of the seeds asked has answered, or that its lookup has failed.
    pub(crate) const fn answered(&mut self) {
        // One answer per seed asked: a count below zero would be an answer nobody awaited,
        // which leaves the count at zero.
        self.num_awaited = self.num_awaited.saturating_sub(1);
    }
}

/// When an address a seed names at `now` (seconds since the Unix epoch) counts as last
/// seen: between [`SEEDED_MIN_AGE_SECS`] and that plus [`SEEDED_AGE_SPREAD_SECS`] before
/// `now`, as `random`, a uniformly random number, picks.
pub(crate) const fn seeded_last_seen(now: u64, random: u64) -> u64 {
    // A time of the node's own book, where an age past the Unix epoch is the epoch. The age
    // is at most 7 days, far below the largest `u64`.
    now.saturating_sub(SEEDED_MIN_AGE_SECS.saturating_add(random % SEEDED_AGE_SPREAD_SECS))
}

#[cfg(test)]
#[path = "seed_schedule_test.rs"]
mod seed_schedule_test;
