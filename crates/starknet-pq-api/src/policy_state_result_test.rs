use serde_json::json;
use starknet_pq_ledger_core::{
    AccountPolicyState, Address, BoundedVec, Delay, LogicalKey, PublicKey, SignatureScheme,
    Triplet, WatcherState, to_prefixed_hex,
};

use super::*;

const REQUESTED_AT: u64 = 1_764_750_000;
const OWN_DUE_AT: u64 = 1_764_836_400;

#[test]
fn test_the_initial_policy_is_written_as_null() {
    let result = PolicyStateResult::from(&PolicyStateAtHead::default());
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"in_force": null, "pending_change": null, "history_watchers": []})
    );
}

#[test]
fn test_pending_change_reports_the_authorizing_row_and_both_deadlines() {
    let result = at(OWN_DUE_AT - 1, &WatcherState::default());
    let pending = result.pending_change.unwrap();
    assert_eq!(pending.triplet_index, TripletIndex::new(0).unwrap());
    assert_eq!(pending.requested_at, DecimalU64(REQUESTED_AT));
    assert_eq!(pending.own_due_at, DecimalU64(OWN_DUE_AT));
    assert_eq!(pending.expected_activation_at, DecimalU64(OWN_DUE_AT));
    let in_force = result.in_force.unwrap();
    assert_eq!(
        PolicyRef::Stored(&in_force).change_policy_triplets()[0].delay(),
        Delay::OneDay
    );
    assert_eq!(
        PolicyRef::Stored(&pending.proposed_policy).change_policy_triplets()[0].delay(),
        Delay::Zero
    );
}

#[test]
fn test_pending_change_reports_whether_it_cancels_transfers() {
    for stop_actions in [true, false] {
        let result = at_change(stop_actions, REQUESTED_AT, &WatcherState::default());
        assert_eq!(
            serde_json::to_value(result).unwrap()["pending_change"]["stop_actions"],
            json!(stop_actions)
        );
    }
}

#[test]
fn test_an_alert_that_holds_a_change_past_its_own_due_at_shows_until_when() {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoDays, OWN_DUE_AT - 1).unwrap();
    let result = at(OWN_DUE_AT, &watcher);
    let pending = result.pending_change.unwrap();
    assert_eq!(pending.own_due_at, DecimalU64(OWN_DUE_AT));
    assert_eq!(
        pending.expected_activation_at,
        DecimalU64(REQUESTED_AT + 172_800)
    );
}

#[test]
fn test_a_change_that_is_due_is_in_force_and_no_longer_pending() {
    let result = at(OWN_DUE_AT, &WatcherState::default());
    assert_eq!(result.pending_change, None);
    assert_eq!(result.in_force, Some(proposal()));
    assert_eq!(result.history_watchers, vec![Address::from([4; 32])]);
}

#[test]
fn test_proposal_reports_the_entire_policy_including_cleared_fields() {
    let result = at(REQUESTED_AT, &WatcherState::default());
    let value = serde_json::to_value(result).unwrap();
    assert_eq!(value["in_force"]["guardian"], to_prefixed_hex(&[3; 32]));
    assert_eq!(
        value["in_force"]["watchers"],
        json!([to_prefixed_hex(&[4; 32])])
    );
    assert_eq!(value["in_force"]["transfer_triplets"][0]["delay_level"], 1);
    assert_eq!(
        value["in_force"]["change_policy_triplets"][0]["delay_level"],
        5
    );
    let initial = json!([{"guardian_required":false,"owner_threshold":1,"delay_level":0}]);
    assert_eq!(
        value["pending_change"]["proposed_policy"],
        json!({
           "keys":[[{"scheme":"slh_blake2s_128s","public_key":to_prefixed_hex(&[2;32])},null]],
           "transfer_triplets":initial,"change_policy_triplets":initial,"guardian":null,
           "watchers":[],"threshold_as_guardian":1,"threshold_as_watcher":null,
           "delayed_fee_cap":"10000000000000000000000"
        })
    );
}

fn key(byte: u8) -> PublicKey {
    PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap()
}

fn proposal() -> AccountPolicy {
    AccountPolicy::single_key(key(2))
}

fn policy(owner: LogicalKey) -> AccountPolicy {
    AccountPolicy::new(
        BoundedVec::new(vec![owner]).unwrap(),
        BoundedVec::new(vec![Triplet::new(true, 1, Delay::TenMinutes).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, Delay::OneDay).unwrap()]).unwrap(),
        Some(Address::from([3; 32])),
        BoundedVec::new(vec![Address::from([4; 32])]).unwrap(),
        Some(1),
        None,
    )
    .unwrap()
}

fn at(timestamp: u64, watcher: &WatcherState) -> PolicyStateResult {
    at_change(true, timestamp, watcher)
}

/// The policy state at `timestamp` of an account that requested [`proposal`] at
/// [`REQUESTED_AT`], canceling its transfers or not, and whose watcher's row is `watcher`.
fn at_change(stop_actions: bool, timestamp: u64, watcher: &WatcherState) -> PolicyStateResult {
    let index = TripletIndex::new(0).unwrap();
    let idle = WatcherState::default();
    let active = policy(LogicalKey::new(key(1), None).unwrap());
    let row = AccountPolicyState::request(None, active, index, true, REQUESTED_AT - 1, |_| &idle)
        .unwrap();
    let changed = AccountPolicyState::request(
        Some(&row),
        proposal(),
        index,
        stop_actions,
        REQUESTED_AT,
        |_| &idle,
    )
    .unwrap();
    let mut history_watchers = Vec::new();
    let view = changed.in_force(timestamp, |address| {
        history_watchers.push(address);
        watcher.history()
    });
    PolicyStateResult::from(&PolicyStateAtHead {
        history_watchers,
        active: Some(view.active.clone()),
        pending: view
            .pending
            .map(|(change, deadline)| (change.clone(), deadline)),
        ..PolicyStateAtHead::default()
    })
}
