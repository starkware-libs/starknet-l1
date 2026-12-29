//! When a local timer of the node next fires.

use std::time::{Duration, Instant};

/// The time `wait` after `now`, for a local timer. One that cannot be represented is `now`:
/// a local timer decides no block and no state, and the timer fires at once.
pub(crate) fn timer_after(now: Instant, wait: Duration) -> Instant {
    now.checked_add(wait).unwrap_or(now)
}

#[cfg(test)]
#[path = "timer_after_test.rs"]
mod timer_after_test;
