use crate::{
    AccountPolicy, AccountPolicyState, Address, BoundedVec, Delay, Digest, LogicalKey, PolicyRef,
    PublicKey, SignatureScheme, Triplet, TripletIndex, WatcherRows, WatcherState,
};

const OLD: Address = Address(Digest([2; 32]));
const SHARED: Address = Address(Digest([3; 32]));
const NEW: Address = Address(Digest([4; 32]));
/// When the change is requested, in Unix seconds.
const REQUESTED_AT: u64 = 200;
/// When the change is in force: the old watcher's alert makes it wait two hours.
const IN_FORCE_AT: u64 = REQUESTED_AT + 7_200;
/// The first second no alert can move the change's deadline: two weeks after its request.
const HISTORIES_END_AT: u64 = REQUESTED_AT + 1_209_600;

#[test]
fn test_in_force_reads_the_rows_that_decide_a_recent_change_once_and_none_after_two_weeks() {
    let (sender, old_policy, proposal) = sender();
    let mut reads = Vec::new();
    let mut rows = WatcherRows::default();

    let waiting = rows.in_force(&sender, IN_FORCE_AT - 1, |id| read(&mut reads, id));
    assert_eq!(waiting.active, &old_policy);
    assert_eq!(
        waiting.pending.map(|(_, deadline)| deadline),
        Some(IN_FORCE_AT)
    );
    assert_eq!(reads, [OLD, SHARED]);

    // The rows are held: a second resolution reads nothing.
    let in_force = rows.in_force(&sender, IN_FORCE_AT, |id| read(&mut reads, id));
    assert_eq!(in_force.active, &proposal);
    assert_eq!(in_force.pending, None);
    assert_eq!(reads, [OLD, SHARED]);
    assert_eq!(rows.num_rows(), 2);

    for (timestamp, expected_reads) in [
        (HISTORIES_END_AT - 1, vec![OLD, SHARED]),
        (HISTORIES_END_AT, vec![]),
    ] {
        let mut reads = Vec::new();
        let mut rows = WatcherRows::default();
        let in_force = rows.in_force(&sender, timestamp, |id| read(&mut reads, id));
        assert_eq!(in_force.active, &proposal, "at {timestamp}");
        assert_eq!(reads, expected_reads, "at {timestamp}");
    }
}

#[test]
fn test_watcher_delay_reads_the_rows_still_unread_and_returns_the_longest_alert() {
    let (sender, old_policy, proposal) = sender();
    let mut reads = Vec::new();
    let mut rows = WatcherRows::default();
    rows.in_force(&sender, IN_FORCE_AT, |id| read(&mut reads, id));

    // Of the proposal's two watchers, the shared one is read already.
    let proposal = PolicyRef::Stored(&proposal);
    assert_eq!(rows.num_missing(proposal), 1);
    assert_eq!(
        rows.watcher_delay(proposal, |id| read(&mut reads, id)),
        Delay::SixHours
    );
    assert_eq!(reads, [OLD, SHARED, NEW]);
    assert_eq!(rows.num_missing(proposal), 0);
    assert_eq!(rows.num_rows(), 3);

    // The old policy's watchers are both read: its longest alert costs no read.
    assert_eq!(
        rows.watcher_delay(PolicyRef::Stored(&old_policy), |id| read(&mut reads, id)),
        Delay::TwoHours
    );
    assert_eq!(
        rows.watcher_delay(PolicyRef::Initial, |id| read(&mut reads, id)),
        Delay::Zero
    );
    assert_eq!(reads, [OLD, SHARED, NEW]);
}

#[test]
fn test_read_missing_reads_each_row_once_in_order_and_keeps_what_was_read() {
    let mut reads = Vec::new();
    let mut rows = WatcherRows::default();
    rows.read_missing(&[SHARED, OLD], |id| read(&mut reads, id));
    rows.read_missing(&[OLD, NEW, SHARED], |id| read(&mut reads, id));
    rows.read_missing(&[], |id| read(&mut reads, id));
    assert_eq!(reads, [SHARED, OLD, NEW]);
    assert_eq!(rows.num_rows(), 3);
    for address in [OLD, SHARED, NEW] {
        assert_eq!(rows.row(address), &watcher(address), "{address:?}");
    }
    assert_eq!(rows.into_row(NEW), watcher(NEW));
}

/// The row of `address`, noted in `reads`.
fn read(reads: &mut Vec<Address>, address: Address) -> WatcherState {
    reads.push(address);
    watcher(address)
}

/// The old watcher alerts for two hours from second 150 and the new one for six, and the
/// shared one is idle.
fn watcher(address: Address) -> WatcherState {
    let mut state = WatcherState::default();
    if address == OLD {
        state.transition(Delay::TwoHours, 150).unwrap();
    } else if address == NEW {
        state.transition(Delay::SixHours, 150).unwrap();
    }
    state
}

/// The row of a sender whose policy names the old and the shared watcher, with a pending
/// change to one that names the shared and the new; then the two policies.
fn sender() -> (AccountPolicyState, AccountPolicy, AccountPolicy) {
    let old_policy = policy(vec![OLD, SHARED]);
    let proposal = policy(vec![SHARED, NEW]);
    let index = TripletIndex::new(0).unwrap();
    let rows = [OLD, SHARED].map(|address| (address, watcher(address)));
    let row_of = |address: Address| {
        let (_, row) = rows.iter().find(|(id, _)| *id == address).unwrap();
        row
    };
    let configured =
        AccountPolicyState::request(None, old_policy.clone(), index, true, 1, row_of).unwrap();
    let sender = AccountPolicyState::request(
        Some(&configured),
        proposal.clone(),
        index,
        false,
        REQUESTED_AT,
        row_of,
    )
    .unwrap();
    (sender, old_policy, proposal)
}

fn policy(watchers: Vec<Address>) -> AccountPolicy {
    let key = PublicKey::new(SignatureScheme::SlhBlake2s128f, &[1; 32]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(key, None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(watchers).unwrap(),
        None,
        Some(1),
    )
    .unwrap()
}
