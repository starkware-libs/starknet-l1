use crate::{
    AccountPolicy, AccountPolicyState, Action, Address, AlertTransitionError, Amount, BalanceError,
    BoundedVec, CancelCount, ChainId, Delay, DelayedTransfer, GasAmount, GasPrice, LogicalKey,
    MAX_BLOCK_TIMESTAMP, Nonce, PreparationError, PreparedAction, PublicKey, ReleaseDecision,
    RoleLists, SignatureScheme, SignerError, TokenId, TransactionVersion, Transfer, Transfers,
    Triplet, TripletIndex, TxBody, WatcherState, balance_after, prepare_action, release_decision,
};

#[test]
fn test_transfer_uses_the_longer_delay_at_the_last_valid_block_timestamp() {
    let sender = configure(Delay::SixHours, vec![Address::from([2; 32])]);
    let mut watcher = WatcherState::default();
    watcher
        .transition(Delay::TwoHours, MAX_BLOCK_TIMESTAMP)
        .unwrap();
    let payment = transfer(&[7]);
    assert_eq!(
        prepare(&payment, Some(&sender), MAX_BLOCK_TIMESTAMP, &watcher),
        Ok(PreparedAction::Queue {
            release_time: MAX_BLOCK_TIMESTAMP + 21_600,
        })
    );
    let timestamp = MAX_BLOCK_TIMESTAMP + 1;
    assert_eq!(
        prepare(&payment, Some(&sender), timestamp, &watcher),
        Err(PreparationError::InvalidTimestamp { timestamp })
    );
}

#[test]
fn test_only_an_immediate_payment_needs_the_principal_at_inclusion() {
    let idle = WatcherState::default();
    let payment = transfer(&[30, 20]);
    let immediate = prepare(&payment, None, 101, &idle).unwrap();
    assert_eq!(immediate, PreparedAction::Pay { total: Amount(50) });
    assert_eq!(
        balance_after(Amount(5), immediate.amount_due_now(), Amount(5)),
        Err(BalanceError::NotCovered)
    );

    let sender = configure(Delay::Zero, vec![Address::from([2; 32])]);
    let mut watcher = idle;
    watcher.transition(Delay::TwoHours, 100).unwrap();
    let queued = prepare(&payment, Some(&sender), 101, &watcher).unwrap();
    assert_eq!(queued, PreparedAction::Queue { release_time: 7301 });
    assert_eq!(
        balance_after(Amount(5), queued.amount_due_now(), Amount(5)),
        Ok(Amount(0))
    );
    assert_eq!(
        prepare(&transfer(&[u128::MAX, 1]), Some(&sender), 101, &watcher),
        Err(PreparationError::AmountOverflow)
    );
}

#[test]
fn test_an_increase_extends_a_due_entry_from_its_request_time_and_a_change_cancels_it() {
    let sender = configure(Delay::TenMinutes, vec![Address::from([2; 32])]);
    let mut watcher = WatcherState::default();
    let payment = transfer(&[3, 4]);
    let queued = prepare(&payment, Some(&sender), 101, &watcher).unwrap();
    assert_eq!(queued, PreparedAction::Queue { release_time: 701 });
    let Action::Transfer { transfers, .. } = &payment.action else {
        unreachable!()
    };
    let entry = DelayedTransfer::new(
        payment.tx_hash(ChainId::DEVNET),
        payment.sender,
        101,
        CancelCount(1),
        Amount(0),
        0,
        transfers.clone(),
    )
    .unwrap();
    watcher.transition(Delay::TwoHours, 700).unwrap();
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(1),
            &sender,
            701,
            GasAmount(19_999),
            |_| panic!("no budget")
        ),
        None
    );
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(1),
            &sender,
            701,
            GasAmount(20_000),
            |_| watcher.clone()
        ),
        Some((
            ReleaseDecision::Reschedule { release_time: 7301 },
            GasAmount(6_000)
        ))
    );
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(1),
            &sender,
            7301,
            GasAmount(20_000),
            |_| watcher.clone()
        ),
        Some((ReleaseDecision::AttemptPayment, GasAmount(0)))
    );

    let PreparedAction::ChangePolicy(next) = prepare(
        &change(true, policy(Delay::Zero, vec![])),
        Some(&sender),
        701,
        &watcher,
    )
    .unwrap() else {
        unreachable!()
    };
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(2),
            &next,
            7301,
            GasAmount(15_999),
            |_| panic!("no budget")
        ),
        None
    );
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(2),
            &next,
            7301,
            GasAmount(16_000),
            |_| panic!("cancellation wins")
        ),
        Some((ReleaseDecision::Canceled, GasAmount(0)))
    );
    assert_eq!(
        prepare(&payment, Some(&next), 7900, &watcher),
        Err(PreparationError::PendingChange)
    );
    assert_eq!(
        prepare(&payment, Some(&next), 7901, &watcher),
        Ok(PreparedAction::Pay { total: Amount(7) })
    );
}

#[test]
fn test_a_pending_change_that_keeps_transfers_takes_new_ones_under_the_policy_in_force() {
    let sender = configure(Delay::TenMinutes, vec![Address::from([2; 32])]);
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 50).unwrap();
    // The change waits the watcher's two hours, to second 7_300.
    let pending = |stop_actions| {
        let PreparedAction::ChangePolicy(row) = prepare(
            &change(stop_actions, policy(Delay::Zero, vec![])),
            Some(&sender),
            100,
            &watcher,
        )
        .unwrap() else {
            unreachable!()
        };
        *row
    };
    let payment = transfer(&[3, 4]);
    // Under the policy in force a transfer waits the longer of its ten minutes and the alert.
    assert_eq!(
        prepare(&payment, Some(&pending(false)), 7_299, &watcher),
        Ok(PreparedAction::Queue {
            release_time: 14_499
        })
    );
    assert_eq!(
        prepare(&payment, Some(&pending(true)), 7_299, &watcher),
        Err(PreparationError::PendingChange)
    );
    // Once the proposal is in force, either change lets it pay at once.
    for stop_actions in [false, true] {
        assert_eq!(
            prepare(&payment, Some(&pending(stop_actions)), 7_300, &watcher),
            Ok(PreparedAction::Pay { total: Amount(7) })
        );
    }
}

#[test]
fn test_a_kept_transfer_is_released_under_the_policy_in_force_at_its_release() {
    let old_address = Address::from([2; 32]);
    let new_address = Address::from([4; 32]);
    let shared_address = Address::from([3; 32]);
    let sender = configure(Delay::TenMinutes, vec![old_address, shared_address]);
    let idle = WatcherState::default();
    let payment = transfer(&[3]);
    let Action::Transfer { transfers, .. } = &payment.action else {
        unreachable!()
    };
    let entry = DelayedTransfer::new(
        payment.tx_hash(ChainId::DEVNET),
        payment.sender,
        100,
        CancelCount(1),
        Amount(0),
        0,
        transfers.clone(),
    )
    .unwrap();
    // The old watcher's alert makes the change wait two hours, to second 7_400. The change
    // keeps the transfer, and proposes other watchers.
    let mut alerting = idle.clone();
    alerting.transition(Delay::TwoHours, 150).unwrap();
    let watcher_at = |address: Address| {
        if address == old_address {
            &alerting
        } else {
            &idle
        }
    };
    let sender = AccountPolicyState::request(
        Some(&sender),
        policy(Delay::Zero, vec![shared_address, new_address]),
        index(),
        false,
        200,
        watcher_at,
    )
    .unwrap();
    // The decision at `timestamp` under `budget`, and the watcher rows it read, in order.
    let decide = |timestamp: u64, budget: GasAmount| {
        let mut reads = Vec::new();
        let decision = release_decision(
            &entry,
            CancelCount(1),
            &sender,
            timestamp,
            budget,
            |address| {
                reads.push(address);
                watcher_at(address).clone()
            },
        );
        (decision, reads)
    };

    // While the change waits, the policy that queued the transfer holds it: its watcher's
    // alert moves the release to two hours after the request. Its two watchers are read once
    // each, for their histories and their alerts.
    assert_eq!(
        decide(700, GasAmount(21_000)),
        (
            Some((
                ReleaseDecision::Reschedule {
                    release_time: 7_300
                },
                GasAmount(3_000)
            )),
            vec![old_address, shared_address]
        )
    );
    // From second 7_400 the proposal is in force: the alert of a watcher it does not name
    // holds the transfer no longer. The histories of the two old watchers decided that, and
    // of the proposal's two only the new one is still to read.
    assert_eq!(
        decide(7_400, GasAmount(25_000)),
        (
            Some((ReleaseDecision::AttemptPayment, GasAmount(0))),
            vec![old_address, shared_address, new_address]
        )
    );
    // A budget that covers the histories, and not the watcher still to read or not the
    // recipient after it, reads no more than the histories. One that does not cover the
    // histories reads nothing.
    for budget in [GasAmount(21_999), GasAmount(24_999)] {
        assert_eq!(
            decide(7_400, budget),
            (None, vec![old_address, shared_address])
        );
    }
    assert_eq!(decide(7_400, GasAmount(17_999)), (None, vec![]));
}

#[test]
fn test_release_reads_the_histories_of_a_pending_change_for_two_weeks_then_its_watchers_alone() {
    let old_address = Address::from([2; 32]);
    let new_address = Address::from([3; 32]);
    let sender = configure(Delay::Zero, vec![old_address]);
    let mut old_watcher = WatcherState::default();
    old_watcher.transition(Delay::TwoHours, 10).unwrap();
    let sender = AccountPolicyState::request(
        Some(&sender),
        policy(Delay::TenMinutes, vec![new_address]),
        index(),
        true,
        20,
        |_| &old_watcher,
    )
    .unwrap();
    // The policy change remains in its stored slot after activation at second 7_220.
    let payment = transfer(&[]);
    old_watcher.transition(Delay::Zero, 7_210).unwrap();
    let queued_transfer = prepare(&payment, Some(&sender), 7_220, &old_watcher).unwrap();
    assert_eq!(
        queued_transfer,
        PreparedAction::Queue {
            release_time: 7_820
        }
    );
    let entry = DelayedTransfer::new(
        payment.tx_hash(ChainId::DEVNET),
        payment.sender,
        7_220,
        CancelCount(2),
        Amount(0),
        0,
        Transfers::new(vec![]).unwrap(),
    )
    .unwrap();
    let idle = WatcherState::default();
    let two_weeks_after_the_request = 20 + Delay::TwoWeeks.seconds();
    for (timestamp, budget, expected_reads) in [
        (7_820, 18_000, vec![old_address, new_address]),
        (
            two_weeks_after_the_request - 1,
            18_000,
            vec![old_address, new_address],
        ),
        (two_weeks_after_the_request, 14_000, vec![new_address]),
    ] {
        let mut reads = Vec::new();
        assert_eq!(
            release_decision(
                &entry,
                CancelCount(2),
                &sender,
                timestamp,
                GasAmount(budget),
                |id| {
                    reads.push(id);
                    if id == old_address {
                        old_watcher.clone()
                    } else {
                        idle.clone()
                    }
                }
            ),
            Some((ReleaseDecision::AttemptPayment, GasAmount(0)))
        );
        assert_eq!(reads, expected_reads);
    }
}

#[test]
fn test_alerts_require_opt_in_and_apply_to_the_previous_watcher_row() {
    let idle = WatcherState::default();
    let alert = body(Action::Alert {
        level: Delay::TwoHours,
    });
    assert_eq!(
        prepare(&alert, None, 10, &idle),
        Err(PreparationError::Signers(SignerError::WatcherDisabled))
    );
    let sender = configure(Delay::Zero, vec![]);
    let PreparedAction::Alert(raised) = prepare(&alert, Some(&sender), 10, &idle).unwrap() else {
        unreachable!()
    };
    assert_eq!(raised.current().unwrap().level_set_at(), 10);
    assert_eq!(
        prepare(&alert, Some(&sender), 11, &raised),
        Err(PreparationError::Alert(AlertTransitionError::Unchanged {
            level: Delay::TwoHours
        }))
    );
    let clear = body(Action::Alert { level: Delay::Zero });
    assert_eq!(
        prepare(&clear, Some(&sender), 7209, &raised),
        Err(PreparationError::Alert(AlertTransitionError::TooEarly {
            lowering_allowed_at: 7210
        }))
    );
    let PreparedAction::Alert(cleared) = prepare(&clear, Some(&sender), 7210, &raised).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(cleared.current(), None);
    assert_eq!(cleared.history(), raised.history());
}

fn prepare(
    body: &TxBody,
    sender: Option<&AccountPolicyState>,
    timestamp: u64,
    watcher: &WatcherState,
) -> Result<PreparedAction, PreparationError> {
    body.check().unwrap();
    let signers = RoleLists::new(
        BoundedVec::new(vec![key()]).unwrap(),
        BoundedVec::new(vec![]).unwrap(),
    )
    .unwrap();
    prepare_action(
        body,
        &signers,
        timestamp,
        |address| {
            assert_eq!(address, body.sender);
            sender
        },
        |_| watcher,
        &[],
    )
    .map(|(action, _)| action)
}

fn configure(delay: Delay, watchers: Vec<Address>) -> AccountPolicyState {
    let PreparedAction::ChangePolicy(row) = prepare(
        &change(true, policy(delay, watchers)),
        None,
        1,
        &WatcherState::default(),
    )
    .unwrap() else {
        unreachable!()
    };
    *row
}

fn change(stop_actions: bool, proposed_policy: AccountPolicy) -> TxBody {
    body(Action::ChangePolicy {
        triplet_index: index(),
        stop_actions,
        proposed_policy,
    })
}

fn policy(delay: Delay, watchers: Vec<Address>) -> AccountPolicy {
    AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(key(), None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, delay).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(watchers).unwrap(),
        None,
        Some(1),
    )
    .unwrap()
}

fn transfer(amounts: &[u128]) -> TxBody {
    let transfers = amounts
        .iter()
        .zip(3_u8..)
        .map(|(&amount, address)| Transfer {
            recipient: Address::from([address; 32]),
            amount: Amount(amount),
        })
        .collect();
    body(Action::Transfer {
        triplet_index: index(),
        token_id: TokenId::Strk,
        transfers: Transfers::new(transfers).unwrap(),
    })
}

fn body(action: Action) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: key().address(),
        nonce: Nonce(0),
        price: GasPrice(1),
        action,
        metadata: None,
    }
}

fn key() -> PublicKey {
    PublicKey::new(SignatureScheme::SlhBlake2s128f, &[1; 32]).unwrap()
}

fn index() -> TripletIndex {
    TripletIndex::new(0).unwrap()
}
