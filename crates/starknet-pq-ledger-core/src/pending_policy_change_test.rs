use crate::{
    AccountPolicy, Address, BoundedVec, Delay, LogicalKey, MAX_BLOCK_TIMESTAMP,
    PendingPolicyChange, PolicyChangeError, PolicyRef, PublicKey, SignatureScheme, Triplet,
    TripletIndex, WatcherHistory,
};

#[test]
fn test_equal_delay_waits_five_minutes_across_roles_and_restarts_both_clocks() {
    let active = policy(Delay::TenMinutes);
    let request = |previous, index, now, watcher| {
        PendingPolicyChange::schedule(
            PolicyRef::Stored(&active),
            previous,
            policy(Delay::Zero),
            TripletIndex::new(index).unwrap(),
            true,
            now,
            watcher,
        )
    };
    let original = request(None, 0, 17, Delay::SixHours).unwrap();
    assert_eq!(
        request(Some(&original), 0, 16, Delay::Zero),
        Err(PolicyChangeError::InvalidTimestamp { requested_at: 16 })
    );
    for index in [0, 1] {
        assert_eq!(
            request(Some(&original), index, 316, Delay::Zero),
            Err(PolicyChangeError::TooEarly { allowed_at: 317 })
        );
    }
    let replacement = request(Some(&original), 1, 317, Delay::Zero).unwrap();
    assert_eq!(replacement.requested_at(), 317);
    assert_eq!(replacement.triplet_index().get(), 1);
    assert_eq!(replacement.initial_effective_delay(), Delay::TenMinutes);
    assert_eq!(replacement.initial_deadline(), 917);
    assert_eq!(replacement.proposal(), &policy(Delay::Zero));
    assert_eq!(
        request(Some(&replacement), 0, 616, Delay::Zero),
        Err(PolicyChangeError::TooEarly { allowed_at: 617 })
    );
}

#[test]
fn test_a_change_that_stops_actions_is_replaced_only_by_one_that_stops_them() {
    let active = policy(Delay::TenMinutes);
    let request = |previous, stop_actions, now| {
        PendingPolicyChange::schedule(
            PolicyRef::Stored(&active),
            previous,
            policy(Delay::Zero),
            TripletIndex::new(0).unwrap(),
            stop_actions,
            now,
            Delay::Zero,
        )
    };
    let keeping = request(None, false, 0).unwrap();
    let stopping = request(None, true, 0).unwrap();
    // The refusal is no matter of spacing: it holds before and from the second an equal
    // delay may replace.
    for now in [0, 299, 300, 599] {
        assert_eq!(
            request(Some(&stopping), false, now),
            Err(PolicyChangeError::StopActionsRequired)
        );
    }
    for (previous, stop_actions) in [(&keeping, false), (&keeping, true), (&stopping, true)] {
        let replacement = request(Some(previous), stop_actions, 300).unwrap();
        assert_eq!(replacement.stop_actions(), stop_actions);
        assert_eq!(replacement.requested_at(), 300);
    }
}

#[test]
fn test_priority_ignores_watcher_holds_remaining_time_and_proposed_delays() {
    let active = policy(Delay::SixHours);
    let request = |previous, index, now, watcher| {
        PendingPolicyChange::schedule(
            PolicyRef::Stored(&active),
            previous,
            policy(Delay::EightWeeks),
            TripletIndex::new(index).unwrap(),
            true,
            now,
            watcher,
        )
    };
    let day = request(None, 2, 0, Delay::Zero).unwrap();
    let held = request(Some(&day), 1, 0, Delay::TwoDays).unwrap();
    assert_eq!(held.initial_deadline(), 172_800);
    assert_eq!(
        request(Some(&held), 2, 86_400, Delay::Zero),
        Err(PolicyChangeError::LongerDelay {
            previous: Delay::SixHours,
            proposed: Delay::OneDay
        })
    );
    let late = request(Some(&day), 1, 86_399, Delay::Zero).unwrap();
    assert_eq!(late.initial_deadline(), 86_399 + 21_600);
}

#[test]
fn test_longest_change_delay_fits_at_the_last_block_timestamp() {
    let scheduled = PendingPolicyChange::schedule(
        PolicyRef::Stored(&policy(Delay::EightWeeks)),
        None,
        policy(Delay::Zero),
        TripletIndex::new(0).unwrap(),
        true,
        MAX_BLOCK_TIMESTAMP,
        Delay::Zero,
    )
    .unwrap();
    assert_eq!(
        scheduled.initial_deadline(),
        MAX_BLOCK_TIMESTAMP + 4_838_400
    );
}

#[test]
fn test_initial_policy_has_only_one_immediate_change_row() {
    let schedule = |index, timestamp, watcher| {
        PendingPolicyChange::schedule(
            PolicyRef::Initial,
            None,
            policy(Delay::OneDay),
            TripletIndex::new(index).unwrap(),
            true,
            timestamp,
            watcher,
        )
    };
    assert_eq!(schedule(0, 17, Delay::Zero).unwrap().initial_deadline(), 17);
    assert_eq!(
        schedule(1, 17, Delay::Zero),
        Err(PolicyChangeError::MissingTriplet {
            index: 1,
            num_rows: 1
        })
    );
    assert_eq!(
        schedule(0, MAX_BLOCK_TIMESTAMP + 1, Delay::Zero),
        Err(PolicyChangeError::InvalidTimestamp {
            requested_at: MAX_BLOCK_TIMESTAMP + 1
        })
    );
    assert_eq!(
        schedule(0, 17, Delay::TenMinutes),
        Err(PolicyChangeError::InvalidWatcherDelay {
            watcher_delay: Delay::TenMinutes
        })
    );
}

#[test]
fn test_replay_follows_the_moving_deadline_and_a_raise_cannot_revive_a_due_change() {
    let account = policy_with_watchers(Delay::TenMinutes, vec![[3; 32].into(), [4; 32].into()]);
    let active = PolicyRef::Stored(&account);
    let pending = PendingPolicyChange::schedule(
        active,
        None,
        policy(Delay::Zero),
        TripletIndex::new(0).unwrap(),
        true,
        100,
        Delay::Zero,
    )
    .unwrap();
    let mut first = WatcherHistory::default();
    let mut second = WatcherHistory::default();
    // Reversing these rows during replay would miss the six-hour extension.
    let high = first.transition(None, Delay::SixHours, 7_299).unwrap();
    first.transition(high, Delay::OneDay, 21_700).unwrap();
    let raise = second.transition(None, Delay::TwoHours, 100).unwrap();
    // Even after clearing, this raise makes the six-hour extension eligible.
    second.transition(raise, Delay::Zero, 7_300).unwrap();
    let history = |address| {
        if address == active.watchers()[0] {
            &first
        } else {
            &second
        }
    };
    assert_eq!(pending.initial_deadline(), 700);
    assert_eq!(pending.pending_deadline(100, active, history), Some(7_300));
    assert_eq!(
        pending.pending_deadline(7_299, active, history),
        Some(21_700)
    );
    assert_eq!(
        pending.pending_deadline(21_699, active, history),
        Some(21_700)
    );
    assert_eq!(pending.pending_deadline(21_700, active, history), None);
    assert_eq!(pending.pending_deadline(100_000, active, history), None);
    assert_eq!(
        pending.pending_deadline(100 + Delay::TwoWeeks.seconds(), active, |_| panic!(
            "past the maximum watcher delay"
        )),
        None
    );
    let replaced = PendingPolicyChange::schedule(
        active,
        Some(&pending),
        policy(Delay::Zero),
        TripletIndex::new(0).unwrap(),
        true,
        400,
        Delay::TwoHours,
    )
    .unwrap();
    assert_eq!(replaced.pending_deadline(400, active, history), Some(7_600));
}

fn policy(delay: Delay) -> AccountPolicy {
    policy_with_watchers(delay, vec![[3; 32].into()])
}

fn policy_with_watchers(delay: Delay, watchers: Vec<Address>) -> AccountPolicy {
    let key = PublicKey::new(SignatureScheme::SlhDsaSha2_128s, &[1; 32]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(key, None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(vec![
            Triplet::new(false, 1, delay).unwrap(),
            Triplet::new(true, 0, delay).unwrap(),
            Triplet::new(true, 1, Delay::OneDay).unwrap(),
        ])
        .unwrap(),
        Some([2; 32].into()),
        BoundedVec::new(watchers).unwrap(),
        None,
        None,
    )
    .unwrap()
}
