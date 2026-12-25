use std::time::Duration;

use super::*;

#[test]
fn a_duration_is_counted_at_the_first_bound_it_does_not_pass() {
    let mut counts = DurationCounts::default();
    assert_eq!(counts.count(), 0);
    assert_eq!(counts.sum_micros(), 0);
    assert!(
        counts
            .cumulative_counts()
            .eq(DURATION_BOUNDS_MS.iter().map(|bound_ms| (*bound_ms, 0)))
    );

    for duration_ms in [0, 1, 2, 3, 60_000, 60_001] {
        counts.observe(Duration::from_millis(duration_ms));
    }
    // A microsecond past a bound is past it, and one below it is not.
    counts.observe(Duration::from_micros(1_001));
    counts.observe(Duration::from_micros(999));
    // Counted in whole microseconds: nothing of this one.
    counts.observe(Duration::from_nanos(999));

    assert_eq!(counts.count(), 9);
    assert_eq!(
        counts.sum_micros(),
        (1 + 2 + 3 + 60_000 + 60_001) * 1_000 + 1_001 + 999
    );
    // The duration past the last bound is in the count alone.
    assert_eq!(
        counts.cumulative_counts().collect::<Vec<_>>(),
        [
            (1, 4),
            (2, 6),
            (5, 7),
            (10, 7),
            (20, 7),
            (50, 7),
            (100, 7),
            (200, 7),
            (500, 7),
            (1_000, 7),
            (2_000, 7),
            (5_000, 7),
            (10_000, 7),
            (20_000, 7),
            (60_000, 8),
        ]
    );
}

#[test]
fn durations_below_a_millisecond_add_up() {
    let mut counts = DurationCounts::default();
    for _ in 0..4 {
        counts.observe(Duration::from_micros(250));
    }
    assert_eq!(counts.count(), 4);
    assert_eq!(counts.sum_micros(), 1_000);
}
