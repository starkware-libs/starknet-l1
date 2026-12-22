use crate::{
    AlertTransitionError, DecodeError, Delay, Encode, MAX_BLOCK_TIMESTAMP, MAX_WATCHER_HISTORY,
    WatcherHistory, decode_exact,
};

#[test]
fn test_transition_rejects_an_increase_contradicting_history() {
    let mut history = WatcherHistory::default();
    history.transition(None, Delay::SixHours, 10).unwrap();
    let before = history.clone();
    // An idle record would allow this raise, but the previous hold cannot have ended.
    assert_eq!(
        history.transition(None, Delay::TwoHours, 11),
        Err(AlertTransitionError::InconsistentHistory {
            timestamp: 11,
            level: Delay::TwoHours,
        })
    );
    assert_eq!(history, before);
}

#[test]
fn test_lowering_prunes_only_raises_before_the_cutoff() {
    let mut history = WatcherHistory::default();
    let first = history.transition(None, Delay::TwoHours, 0).unwrap();
    let at_cutoff = history.transition(first, Delay::SixHours, 1).unwrap();
    let last = history.transition(at_cutoff, Delay::OneDay, 2).unwrap();
    let timestamp = Delay::TwoWeeks.seconds() + 1;
    assert_eq!(
        history.transition(last, Delay::OneDay, timestamp),
        Err(AlertTransitionError::Unchanged {
            level: Delay::OneDay
        })
    );
    assert_eq!(
        history.increases(),
        &[first.unwrap(), at_cutoff.unwrap(), last.unwrap()]
    );
    history
        .transition(last, Delay::TwoHours, timestamp)
        .unwrap();
    assert_eq!(history.increases(), &[at_cutoff.unwrap(), last.unwrap()]);
}

#[test]
fn test_a_raise_prunes_only_entries_older_than_two_weeks() {
    let mut history = WatcherHistory::default();
    let raised = history.transition(None, Delay::TwoHours, 0).unwrap();
    let cutoff = Delay::TwoWeeks.seconds();
    let idle = history.transition(raised, Delay::Zero, cutoff).unwrap();
    let active = history.transition(idle, Delay::TwoHours, cutoff).unwrap();
    assert_eq!(history.increases().len(), 2);
    let snapshot = history.encode();
    let previous = history.clone();
    history
        .transition(active, Delay::SixHours, cutoff + 1)
        .unwrap();
    assert_eq!(
        history
            .increases()
            .iter()
            .map(|a| a.level_set_at())
            .collect::<Vec<_>>(),
        [cutoff, cutoff + 1]
    );
    assert_eq!(decode_exact::<WatcherHistory>(&snapshot), Ok(previous));
}

#[test]
fn test_a_full_window_fits_and_the_decoder_rejects_an_excess_count() {
    let mut history = WatcherHistory::default();
    let mut active = None;
    for interval in 0..=168 {
        let now = interval * Delay::TwoHours.seconds();
        if active.is_some() {
            active = history.transition(active, Delay::Zero, now).unwrap();
        }
        active = history.transition(active, Delay::TwoHours, now).unwrap();
    }
    for level in [
        Delay::SixHours,
        Delay::OneDay,
        Delay::TwoDays,
        Delay::FourDays,
        Delay::OneWeek,
        Delay::TwoWeeks,
    ] {
        active = history
            .transition(active, level, Delay::TwoWeeks.seconds())
            .unwrap();
    }
    let encoded = history.encode();
    assert_eq!(encoded.len(), 1_576);
    assert_eq!(u16::from(encoded[0]), MAX_WATCHER_HISTORY);
    assert_eq!(decode_exact::<WatcherHistory>(&encoded), Ok(history));
    assert_eq!(
        decode_exact::<WatcherHistory>(&encoded[..5]),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 4,
        })
    );
    let mut truncated = encoded[..10].to_vec();
    truncated[0] = 2;
    assert_eq!(
        decode_exact::<WatcherHistory>(&truncated),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 0,
        })
    );
    assert_eq!(
        decode_exact::<WatcherHistory>(&[176]),
        Err(DecodeError::LengthOverCap {
            type_name: "WatcherHistory",
            len: 176,
            cap: usize::from(MAX_WATCHER_HISTORY),
        })
    );
}

#[test]
fn test_history_rejects_invalid_stored_alerts() {
    let single = |timestamp: u64, level: Delay| {
        let mut bytes = vec![1];
        timestamp.encode_to(&mut bytes);
        level.encode_to(&mut bytes);
        decode_exact::<WatcherHistory>(&bytes)
    };
    for level in [
        Delay::Zero,
        Delay::TenMinutes,
        Delay::ThirtyMinutes,
        Delay::FourWeeks,
        Delay::EightWeeks,
    ] {
        assert_eq!(
            single(17, level),
            Err(DecodeError::Invalid {
                type_name: "WatcherAlert",
                reason: "a recorded increase requires a watcher level from two hours through two weeks",
            })
        );
    }
    assert_eq!(
        single(MAX_BLOCK_TIMESTAMP + 1, Delay::TwoHours),
        Err(DecodeError::Invalid {
            type_name: "WatcherAlert",
            reason: "a stored time is at most the last timestamp a block may carry",
        })
    );
}

#[test]
fn test_history_rejects_impossible_order_and_span() {
    let order = "increases must follow block order and respect the previous hold";
    for (timestamp, level, reason) in [
        (16, Delay::SixHours, order),
        (17, Delay::TwoHours, order),
        (
            18 + Delay::TwoWeeks.seconds(),
            Delay::SixHours,
            "increases span more than fourteen days",
        ),
    ] {
        let mut bytes = vec![2];
        17_u64.encode_to(&mut bytes);
        Delay::TwoHours.encode_to(&mut bytes);
        timestamp.encode_to(&mut bytes);
        level.encode_to(&mut bytes);
        assert_eq!(
            decode_exact::<WatcherHistory>(&bytes),
            Err(DecodeError::Invalid {
                type_name: "WatcherHistory",
                reason
            })
        );
    }
}
