use super::*;
use crate::decode_exact;

const INCONSISTENT_ALERT: DecodeError = DecodeError::Invalid {
    type_name: "WatcherState",
    reason: "current alert must match the last raise or a subsequent decrease",
};

#[test]
fn test_a_decrease_round_trips_only_after_the_last_raise_has_been_held() {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::SixHours, 1).unwrap();
    let due = watcher.current().unwrap().lowering_allowed_at();
    watcher.transition(Delay::TwoHours, due).unwrap();
    let mut bytes = watcher.encode();
    assert_eq!(decode_exact::<WatcherState>(&bytes), Ok(watcher));
    // The current alert's level_set_at follows the one-byte presence flag.
    bytes[1..9].copy_from_slice(&(due - 1).to_le_bytes());
    assert_eq!(
        decode_exact::<WatcherState>(&bytes),
        Err(INCONSISTENT_ALERT)
    );
}

#[test]
fn test_decreases_after_two_weeks_keep_only_the_last_raise_until_clear_or_increase() {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 0).unwrap();
    watcher.transition(Delay::OneDay, 0).unwrap();
    let last_raise = watcher.current().unwrap();
    let mut timestamp = Delay::TwoWeeks.seconds() + 1;
    for level in [Delay::SixHours, Delay::TwoHours] {
        watcher.transition(level, timestamp).unwrap();
        assert_eq!(watcher.history().increases(), &[last_raise]);
        assert_eq!(
            decode_exact::<WatcherState>(&watcher.encode()).unwrap(),
            watcher
        );
        timestamp += level.seconds();
    }

    let mut cleared = watcher.clone();
    cleared.transition(Delay::Zero, timestamp).unwrap();
    assert_eq!(cleared, WatcherState::default());

    watcher.transition(Delay::SixHours, timestamp).unwrap();
    assert_eq!(watcher.history().increases(), &[watcher.current().unwrap()]);
    assert_eq!(decode_exact::<WatcherState>(&watcher.encode()), Ok(watcher));
}

#[test]
fn test_malformed_watcher_rows_are_rejected() {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 1).unwrap();
    let mut bytes = watcher.encode();
    for end in 0..bytes.len() {
        let result = decode_exact::<WatcherState>(&bytes[..end]);
        assert!(
            matches!(result, Err(DecodeError::UnexpectedEnd { .. })),
            "prefix of {end} bytes decoded as {result:?}"
        );
    }

    let mut level_above_last_raise = bytes.clone();
    // The current level claims six hours but the last raise is two hours.
    level_above_last_raise[9] = 4;
    assert_eq!(
        decode_exact::<WatcherState>(&level_above_last_raise),
        Err(INCONSISTENT_ALERT)
    );

    bytes.push(0);
    assert_eq!(
        decode_exact::<WatcherState>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    assert_eq!(
        decode_exact::<WatcherState>(&[2, 0]),
        Err(DecodeError::UnknownTag {
            type_name: "WatcherState.current",
            tag: 2
        })
    );

    // Retain a present current alert but replace all recorded raises with the empty list.
    let mut no_recorded_raises = vec![1];
    watcher
        .current()
        .unwrap()
        .encode_to(&mut no_recorded_raises);
    WatcherHistory::default().encode_to(&mut no_recorded_raises);
    assert_eq!(
        decode_exact::<WatcherState>(&no_recorded_raises),
        Err(INCONSISTENT_ALERT)
    );
}
