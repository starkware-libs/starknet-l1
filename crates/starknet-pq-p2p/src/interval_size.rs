//! The size of an interval, the run of consecutive ranges one reply lists (design §8.5), and
//! whether it fits the reply.

use crate::proven_ranges_reply::MAX_PROVEN_RANGES_PER_REPLY;
use starknet_pq_authorization_proof::MAX_INTERVAL_ENTRIES;

/// Most transactions of the blocks of one reply's ranges. A transaction the proof does not
/// cover adds no entry, so [`MAX_INTERVAL_ENTRIES`] does not bound what a node reads, or fetches
/// and executes in memory, for one reply: the transactions need a cap of their own, here twice
/// the entries of an interval. Provisional (design §8.11).
pub const MAX_INTERVAL_TXS: u64 = 2 * MAX_INTERVAL_ENTRIES;

/// The size of a run of consecutive ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IntervalSize {
    pub num_ranges: u64,
    /// Transactions of the ranges' blocks, covered or not.
    pub num_txs: u64,
    /// Entries of the ranges' blocks: one per signature a proof covers.
    pub num_entries: u64,
}

impl IntervalSize {
    /// No range.
    pub const EMPTY: Self = Self {
        num_ranges: 0,
        num_txs: 0,
        num_entries: 0,
    };

    /// The size of this run followed by `next`; `None` if a count would pass `u64::MAX`, which
    /// no counts of ranges a node verified do.
    #[must_use]
    pub const fn checked_plus(self, next: Self) -> Option<Self> {
        let (Some(num_ranges), Some(num_txs), Some(num_entries)) = (
            self.num_ranges.checked_add(next.num_ranges),
            self.num_txs.checked_add(next.num_txs),
            self.num_entries.checked_add(next.num_entries),
        ) else {
            return None;
        };
        Some(Self {
            num_ranges,
            num_txs,
            num_entries,
        })
    }

    /// Whether an interval of this size is one a node accepts in one reply: at most
    /// [`MAX_INTERVAL_ENTRIES`] entries, [`MAX_PROVEN_RANGES_PER_REPLY`] ranges and
    /// [`MAX_INTERVAL_TXS`] transactions.
    pub const fn fits_one_reply(&self) -> bool {
        self.num_entries <= MAX_INTERVAL_ENTRIES
            && self.num_ranges <= MAX_PROVEN_RANGES_PER_REPLY as u64
            && self.num_txs <= MAX_INTERVAL_TXS
    }
}

#[cfg(test)]
#[path = "interval_size_test.rs"]
mod interval_size_test;
