use proptest::prelude::*;

use super::{DECAY_ONE, ONE, Reliability, WINDOWS, decay};

const TEN_MINUTES: u64 = 600;
const WINDOW_SECS: [u64; 5] = [7_200, 28_800, 86_400, 604_800, 2_592_000];

fn visited(outcomes: impl IntoIterator<Item = bool>) -> Reliability {
    let mut reliability = Reliability::default();
    for was_up in outcomes {
        reliability.record_visit(was_up, TEN_MINUTES);
    }
    reliability
}

#[test]
fn a_score_decays_to_one_over_e_in_its_window() {
    // e^-1 times 2^64, rounded down.
    const ONE_OVER_E: u128 = 6_786_177_901_268_885_274;
    for (window, secs) in WINDOWS.iter().zip(WINDOW_SECS) {
        let difference = decay(window.decay_per_sec, secs).abs_diff(ONE_OVER_E);
        // Within 2^-40 of one.
        assert!(difference < 1 << 24, "{secs}: off by {difference}");
    }
}

#[test]
fn decay_is_one_after_no_time_and_none_after_all_time() {
    assert_eq!(decay(WINDOWS[0].decay_per_sec, 0), DECAY_ONE);
    assert_eq!(decay(WINDOWS[4].decay_per_sec, u64::MAX), 0);
}

#[test]
fn the_first_visit_sets_every_score() {
    assert_eq!(visited([true]).scores, [ONE; 5]);
    assert_eq!(visited([false]).scores, [0; 5]);
}

#[test]
fn an_early_node_is_good_from_half_its_visits() {
    assert!(!Reliability::default().is_good());
    assert!(visited([true]).is_good());
    assert!(visited([false, true]).is_good());
    assert!(!visited([false]).is_good());
    assert!(!visited([false, false, true]).is_good());
}

/// Up for a day, then down: after 8 visits, 80 minutes, no window with a high threshold holds,
/// and the month's, which asks for 35%, still does.
#[test]
fn a_node_with_a_long_good_record_outlasts_a_short_outage() {
    let day_up = std::iter::repeat_n(true, 144);
    let short_outage = std::iter::repeat_n(false, 8);
    let reliability = visited(day_up.chain(short_outage));
    assert!(reliability.scores[0] * 100 < 85 * ONE);
    assert!(reliability.is_good());
}

#[test]
fn a_node_that_is_mostly_down_is_not_good() {
    let one_in_five = (0..200).map(|visit| visit % 5 == 0);
    assert!(!visited(one_in_five).is_good());
}

#[test]
fn a_score_is_the_mean_of_the_visits_until_they_fill_its_window() {
    let month_score = visited([true, false, false, true]).scores[4];
    // Each visit rounds down by less than two.
    assert!(
        (ONE / 2 - 8..=ONE / 2).contains(&month_score),
        "{month_score}"
    );
}

#[test]
fn a_stored_record_out_of_range_is_refused() {
    let largest = format!(r#"{{"scores":[{ONE},0,0,0,0],"num_visits":2,"num_successes":2}}"#);
    assert_eq!(
        serde_json::from_str::<Reliability>(&largest).unwrap(),
        Reliability {
            scores: [ONE, 0, 0, 0, 0],
            num_visits: 2,
            num_successes: 2,
        }
    );
    let above_one = largest.replace(&ONE.to_string(), &(ONE + 1).to_string());
    let error = serde_json::from_str::<Reliability>(&above_one).unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("a reliability score above one")
    );
    let more_successes = largest.replace(r#""num_successes":2"#, r#""num_successes":3"#);
    let error = serde_json::from_str::<Reliability>(&more_successes).unwrap_err();
    assert!(error.to_string().starts_with("more successful visits"));
}

proptest! {
    /// Whatever the visits and the times between them, a score stays within its range.
    #[test]
    fn scores_stay_between_zero_and_one(
        visits in proptest::collection::vec((any::<bool>(), any::<u64>()), 1..50)
    ) {
        let mut reliability = Reliability::default();
        for (was_up, secs_since_last) in visits {
            reliability.record_visit(was_up, secs_since_last);
            prop_assert!(reliability.scores.iter().all(|score| *score <= ONE));
        }
    }
}
