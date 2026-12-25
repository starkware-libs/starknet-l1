//! Durations counted for metrics. The node reads them from `std::time::Instant`, which it
//! uses for these metrics and for nothing else: its clock is the `now` its caller passes, and
//! no decision reads a duration.

use std::time::Duration;

/// Bounds of the durations of pruning batches, block connections, ticks and storage writes,
/// in milliseconds.
pub const DURATION_BOUNDS_MS: &[u64] = &[
    1, 2, 5, 10, 20, 50, 100, 200, 500, 1_000, 2_000, 5_000, 10_000, 20_000, 60_000,
];

/// Microseconds in a millisecond.
const MICROS_PER_MILLI: u64 = 1_000;

/// A histogram of durations over [`DURATION_BOUNDS_MS`] that is `Copy`, so that it fits the
/// node's metrics. Counts and the sum saturate: metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DurationCounts {
    /// `bucket_counts[i]` counts the durations above bound `i - 1` and at most bound `i`; the
    /// last entry those above every bound.
    bucket_counts: [u64; DURATION_BOUNDS_MS.len() + 1],
    sum_micros: u64,
}

impl DurationCounts {
    /// Counts `duration`, in whole microseconds: a write of a database that does not wait for
    /// the disk takes less than a millisecond, and the sum of many is what a rate is read from.
    pub fn observe(&mut self, duration: Duration) {
        let duration_micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        let bucket = DURATION_BOUNDS_MS.partition_point(|upper_bound_ms| {
            upper_bound_ms.saturating_mul(MICROS_PER_MILLI) < duration_micros
        });
        self.bucket_counts[bucket] = self.bucket_counts[bucket].saturating_add(1);
        self.sum_micros = self.sum_micros.saturating_add(duration_micros);
    }

    /// The number of durations counted.
    pub fn count(&self) -> u64 {
        self.bucket_counts
            .iter()
            .fold(0, |count, bucket_count| count.saturating_add(*bucket_count))
    }

    /// The sum of the durations counted, in microseconds.
    pub const fn sum_micros(&self) -> u64 {
        self.sum_micros
    }

    /// Each bound in milliseconds with the number of durations at or below it, in increasing
    /// order of the bounds. The durations above the last bound are in [`Self::count`] only.
    pub fn cumulative_counts(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        DURATION_BOUNDS_MS.iter().zip(&self.bucket_counts).scan(
            0u64,
            |cumulative_count, (upper_bound_ms, bucket_count)| {
                *cumulative_count = cumulative_count.saturating_add(*bucket_count);
                Some((*upper_bound_ms, *cumulative_count))
            },
        )
    }
}

#[cfg(test)]
#[path = "duration_counts_test.rs"]
mod duration_counts_test;
