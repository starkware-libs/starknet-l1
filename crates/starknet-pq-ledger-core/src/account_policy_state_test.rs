use crate::{
    AccountPolicy, AccountPolicyState, Address, BoundedVec, CancelCount, DecodeError, Delay,
    Encode, LogicalKey, PolicyChangeError, PublicKey, SignatureScheme, Triplet, TripletIndex,
    WatcherState, decode_exact,
};

#[test]
fn test_initial_policy_activates_immediately_and_delayed_replacement_folds_on_next_write() {
    let first = policy(Delay::TwoHours, vec![]);
    let second = policy(Delay::TenMinutes, vec![]);
    let index = TripletIndex::new(0).unwrap();
    let request = |row: Option<&AccountPolicyState>, proposal, timestamp| {
        AccountPolicyState::request(row, proposal, index, timestamp, |_| panic!("no watchers"))
            .unwrap()
    };
    let first_row = request(None, first.clone(), 100);
    assert_eq!(first_row.cancel_count(), CancelCount(1));
    assert_eq!(first_row.in_force(100, |_| unreachable!()).active, &first);
    let pending_row = request(Some(&first_row), second.clone(), 100);
    let bytes = pending_row.encode();
    let mut expected = vec![1, 1, 3]; // One logical key, one slot, BLAKE2s-128f.
    expected.extend([1; 32]);
    expected.extend([1, 0, 1, 0, 1, 0, 1, 3]); // Immediate transfer, two-hour change.
    expected.extend([0; 4]); // No guardian, watchers or role thresholds.
    expected.extend(2_u64.to_le_bytes());
    expected.push(1); // Pending proposal follows.
    expected.extend(second.encode());
    expected.push(0); // First change triplet.
    expected.extend(100_u64.to_le_bytes());
    expected.push(3); // Two hours.
    assert_eq!(bytes, expected);
    let restored = decode_exact::<AccountPolicyState>(&bytes).unwrap();
    assert_eq!(restored, pending_row);
    let waiting = restored.in_force(7299, |_| unreachable!());
    assert_eq!(waiting.active, &first);
    assert_eq!(waiting.pending.unwrap().1, 7300);
    let due = restored.in_force(7300, |_| unreachable!());
    assert_eq!(due.active, &second);
    assert_eq!(due.pending, None);
    assert_eq!(restored.encode(), bytes);
    let next = request(Some(&restored), first, 7300);
    assert_eq!(next.cancel_count(), CancelCount(3));
    let after = next.in_force(7300, |_| unreachable!());
    assert_eq!(after.active, &second);
    assert_eq!(after.pending.unwrap().1, 7900);
}

#[test]
fn test_removing_a_watcher_uses_its_raises_until_the_extended_deadline() {
    let address = Address::from([2; 32]);
    let index = TripletIndex::new(0).unwrap();
    let first = policy(Delay::TenMinutes, vec![address]);
    let second = policy(Delay::Zero, vec![Address::from([3; 32])]);
    let row =
        AccountPolicyState::request(None, first.clone(), index, 0, |_| unreachable!()).unwrap();
    assert!(row.activation_watchers(0).is_empty());
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 10).unwrap();
    let row = AccountPolicyState::request(Some(&row), second.clone(), index, 100, |id| {
        assert_eq!(id, address);
        &watcher
    })
    .unwrap();
    let saved = decode_exact::<AccountPolicyState>(&row.encode()).unwrap();
    let cutoff = 100 + Delay::TwoWeeks.seconds();
    assert_eq!(saved.activation_watchers(cutoff - 1), &[address]);
    assert!(saved.activation_watchers(cutoff).is_empty());
    watcher.transition(Delay::SixHours, 7299).unwrap();
    let before = saved.in_force(21699, |_| watcher.history());
    assert_eq!(before.active, &first);
    assert_eq!(before.pending.unwrap().1, 21700);
    let after = saved.in_force(21700, |_| watcher.history());
    assert_eq!(after.active, &second);
    assert_eq!(after.pending, None);
    assert_eq!(watcher.current().unwrap().level(), Delay::SixHours);
}

#[test]
fn test_initial_waits_at_least_two_weeks_need_no_history_even_while_pending() {
    let index = TripletIndex::new(0).unwrap();
    let idle_watcher = WatcherState::default();
    for delay in [Delay::TwoWeeks, Delay::FourWeeks] {
        let active_policy = policy(delay, vec![Address::from([2; 32])]);
        let row =
            AccountPolicyState::request(None, active_policy.clone(), index, 0, |_| unreachable!())
                .unwrap();
        let row = AccountPolicyState::request(
            Some(&row),
            policy(Delay::Zero, vec![]),
            index,
            100,
            |_| &idle_watcher,
        )
        .unwrap();
        assert!(row.activation_watchers(100).is_empty());
        let view = row.in_force(100, |_| unreachable!());
        assert_eq!(view.active, &active_policy);
        assert_eq!(view.pending.unwrap().1, 100 + delay.seconds());
    }
}

#[test]
fn test_decoding_checks_the_stored_triplet_and_the_effective_delay() {
    let index = TripletIndex::new(0).unwrap();
    let policy = policy(Delay::TwoHours, vec![]);
    let first =
        AccountPolicyState::request(None, policy.clone(), index, 10, |_| unreachable!()).unwrap();
    let pending_row =
        AccountPolicyState::request(Some(&first), policy, index, 50, |_| unreachable!()).unwrap();
    let mut bytes = pending_row.encode();
    assert_eq!(
        decode_exact::<AccountPolicyState>(&bytes[..bytes.len() - 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
    let mut first_pending = pending_row.clone();
    first_pending.cancel_count = CancelCount(1);
    assert_eq!(
        decode_exact::<AccountPolicyState>(&first_pending.encode()),
        Err(DecodeError::Invalid {
            type_name: "AccountPolicyState",
            reason: "the first change is immediate and every change increments the cancellation count",
        })
    );
    for delay in [Delay::Zero, Delay::TenMinutes, Delay::SixHours] {
        *bytes.last_mut().unwrap() = delay.encode()[0];
        assert_eq!(
            decode_exact::<AccountPolicyState>(&bytes),
            Err(DecodeError::Invalid {
                type_name: "PendingPolicyChange",
                reason: "impossible initial delay for the selected triplet and watchers",
            })
        );
    }
    let mut bytes = pending_row.encode();
    let index_position = bytes.len() - 1 - size_of::<u64>() - 1;
    bytes[index_position] = 1;
    assert_eq!(
        decode_exact::<AccountPolicyState>(&bytes),
        Err(DecodeError::Invalid {
            type_name: "PendingPolicyChange",
            reason: "missing change triplet in the stored policy",
        })
    );
}

#[test]
fn test_rejects_invalid_policy_row_counts_tags_and_trailing_bytes() {
    let mut row = AccountPolicyState {
        stored: policy(Delay::Zero, vec![]),
        cancel_count: CancelCount(0),
        pending: None,
    };
    assert_eq!(
        decode_exact::<AccountPolicyState>(&row.encode()),
        Err(DecodeError::Invalid {
            type_name: "AccountPolicyState",
            reason: "the first change is immediate and every change increments the cancellation count",
        })
    );
    assert_eq!(
        decode_exact::<AccountPolicyState>(&[13]),
        Err(DecodeError::LengthOverCap {
            type_name: "AccountPolicy.keys",
            len: 13,
            cap: 12,
        })
    );
    row.cancel_count = CancelCount(1);
    let mut bytes = row.encode();
    *bytes.last_mut().unwrap() = 2;
    assert_eq!(
        decode_exact::<AccountPolicyState>(&bytes),
        Err(DecodeError::UnknownTag {
            type_name: "AccountPolicyState.pending",
            tag: 2,
        })
    );
    let mut bytes = row.encode();
    bytes.push(0);
    assert_eq!(
        decode_exact::<AccountPolicyState>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn test_cancel_count_reaches_its_maximum_then_refuses_another_change() {
    let row = AccountPolicyState {
        stored: policy(Delay::Zero, vec![]),
        cancel_count: CancelCount(u64::MAX - 1),
        pending: None,
    };
    let request = |row: &AccountPolicyState| {
        AccountPolicyState::request(
            Some(row),
            policy(Delay::Zero, vec![]),
            TripletIndex::new(0).unwrap(),
            100,
            |_| unreachable!(),
        )
    };
    let last_row = request(&row).unwrap();
    assert_eq!(last_row.cancel_count(), CancelCount(u64::MAX));
    let before = last_row.encode();
    assert_eq!(
        request(&last_row),
        Err(PolicyChangeError::CancelCountOverflow)
    );
    assert_eq!(last_row.encode(), before);
}

#[test]
fn test_immediate_replacement_discards_a_pending_change_and_advances_the_count() {
    let owner = policy_with_changes(&[Delay::TwoHours, Delay::Zero], vec![]);
    let request = |row: Option<&AccountPolicyState>, proposal, index| {
        AccountPolicyState::request(
            row,
            proposal,
            TripletIndex::new(index).unwrap(),
            100,
            |_| unreachable!(),
        )
        .unwrap()
    };
    let initial = request(None, owner, 0);
    let waiting = request(Some(&initial), policy(Delay::OneDay, vec![]), 0);
    assert_eq!(
        waiting.in_force(100, |_| unreachable!()).pending.unwrap().1,
        7300
    );
    let replacement = policy(Delay::OneWeek, vec![]);
    let row = request(Some(&waiting), replacement.clone(), 1);
    assert_eq!(row.cancel_count(), CancelCount(3));
    assert_eq!(row.pending, None);
    assert_eq!(row.in_force(100, |_| unreachable!()).active, &replacement);
}

fn policy(delay: Delay, watchers: Vec<Address>) -> AccountPolicy {
    policy_with_changes(&[delay], watchers)
}

fn policy_with_changes(delays: &[Delay], watchers: Vec<Address>) -> AccountPolicy {
    let key = PublicKey::new(SignatureScheme::SlhBlake2s128f, &[1; 32]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(key, None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(
            delays
                .iter()
                .map(|&delay| Triplet::new(false, 1, delay).unwrap())
                .collect(),
        )
        .unwrap(),
        None,
        BoundedVec::new(watchers).unwrap(),
        None,
        None,
    )
    .unwrap()
}
