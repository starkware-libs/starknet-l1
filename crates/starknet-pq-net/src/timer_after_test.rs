use std::time::{Duration, Instant};

use super::timer_after;

#[test]
fn a_timer_fires_the_wait_after_now() {
    let now = Instant::now();
    let wait = Duration::from_secs(45);
    assert_eq!(timer_after(now, wait).duration_since(now), wait);
}

#[test]
fn a_timer_whose_time_cannot_be_represented_fires_now() {
    let now = Instant::now();
    assert_eq!(timer_after(now, Duration::MAX), now);
}
