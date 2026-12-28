use std::time::{Duration, Instant};

use crate::seed_schedule::{
    SEEDED_AGE_SPREAD_SECS, SEEDED_MIN_AGE_SECS, SeedSchedule, seeded_last_seen,
};

const WAIT: Duration = Duration::from_secs(11);

/// The names `seed0` to the one before `seed{num_seeds}`.
fn seeds(num_seeds: usize) -> Vec<String> {
    (0..num_seeds)
        .map(|number| format!("seed{number}"))
        .collect()
}

#[test]
fn node_with_an_empty_book_asks_three_seeds_at_once() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(seeds(5), 0, WAIT, start);
    assert_eq!(
        schedule.next_seeds(start, true, 0),
        ["seed0", "seed1", "seed2"]
    );
}

#[test]
fn seeds_are_asked_in_their_order_from_the_one_the_random_number_picks() {
    let start = Instant::now();
    // 7 = 5 + 2, so the third of five seeds is the first asked.
    let mut schedule = SeedSchedule::new(seeds(5), 7, WAIT, start);
    assert_eq!(
        schedule.next_seeds(start, true, 0),
        ["seed2", "seed3", "seed4"]
    );
    for _ in 0..3 {
        schedule.answered();
    }
    assert_eq!(schedule.next_seeds(start, true, 0), ["seed0", "seed1"]);
}

#[test]
fn no_seed_is_asked_while_an_answer_is_awaited() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(seeds(5), 0, WAIT, start);
    assert_eq!(schedule.next_seeds(start, true, 0).len(), 3);
    schedule.answered();
    schedule.answered();
    assert_eq!(
        schedule.next_seeds(start + WAIT, true, 0),
        Vec::<String>::new()
    );
    schedule.answered();
    assert_eq!(
        schedule.next_seeds(start + WAIT, true, 0),
        ["seed3", "seed4"]
    );
}

#[test]
fn node_whose_book_holds_an_address_asks_only_after_the_wait() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(seeds(1), 0, WAIT, start);
    let before = start + WAIT - Duration::from_nanos(1);
    assert_eq!(schedule.next_seeds(before, false, 0), Vec::<String>::new());
    assert_eq!(schedule.next_seeds(start + WAIT, false, 0), ["seed0"]);
}

/// The wait starts again at each query: a book that the first seeds filled gives its
/// addresses the wait before the next seeds are asked.
#[test]
fn next_seeds_are_asked_one_wait_after_the_last_once_the_book_holds_an_address() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(seeds(4), 0, WAIT, start);
    let first_query = start + Duration::from_secs(1);
    assert_eq!(schedule.next_seeds(first_query, true, 0).len(), 3);
    for _ in 0..3 {
        schedule.answered();
    }
    let before = first_query + WAIT - Duration::from_nanos(1);
    assert_eq!(schedule.next_seeds(before, false, 0), Vec::<String>::new());
    assert_eq!(schedule.next_seeds(first_query + WAIT, false, 0), ["seed3"]);
}

/// Two outbound peers at the time to ask end the asking for good; one does not.
#[test]
fn node_with_two_outbound_peers_asks_no_seed_then_or_later() {
    let start = Instant::now();
    let mut with_one = SeedSchedule::new(seeds(1), 0, WAIT, start);
    assert_eq!(with_one.next_seeds(start + WAIT, false, 1), ["seed0"]);

    let mut with_two = SeedSchedule::new(seeds(1), 0, WAIT, start);
    assert_eq!(
        with_two.next_seeds(start + WAIT, false, 2),
        Vec::<String>::new()
    );
    assert_eq!(
        with_two.next_seeds(start + 2 * WAIT, true, 0),
        Vec::<String>::new()
    );
}

/// Peers a node has before the wait is over do not end the asking: they are counted when
/// the time to ask comes.
#[test]
fn outbound_peers_before_the_wait_is_over_do_not_end_the_asking() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(seeds(1), 0, WAIT, start);
    assert_eq!(schedule.next_seeds(start, false, 2), Vec::<String>::new());
    assert_eq!(schedule.next_seeds(start + WAIT, false, 0), ["seed0"]);
}

#[test]
fn node_without_seeds_asks_none() {
    let start = Instant::now();
    let mut schedule = SeedSchedule::new(Vec::new(), 5, WAIT, start);
    assert_eq!(
        schedule.next_seeds(start + WAIT, true, 0),
        Vec::<String>::new()
    );
}

#[test]
fn address_of_a_seed_counts_as_seen_three_to_seven_days_ago() {
    let now = 1_800_000_000;
    assert_eq!(seeded_last_seen(now, 0), now - SEEDED_MIN_AGE_SECS);
    assert_eq!(
        seeded_last_seen(now, SEEDED_AGE_SPREAD_SECS - 1),
        now - SEEDED_MIN_AGE_SECS - SEEDED_AGE_SPREAD_SECS + 1
    );
    assert_eq!(
        seeded_last_seen(now, SEEDED_AGE_SPREAD_SECS),
        now - SEEDED_MIN_AGE_SECS
    );
    assert_eq!(SEEDED_MIN_AGE_SECS, 3 * 86_400);
    assert_eq!(SEEDED_MIN_AGE_SECS + SEEDED_AGE_SPREAD_SECS, 7 * 86_400);
    // A clock near the epoch gives the epoch.
    assert_eq!(seeded_last_seen(10, 0), 0);
}
