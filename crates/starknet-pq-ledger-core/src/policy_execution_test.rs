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
    let alert = watcher.current();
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
            |_| alert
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
            |_| alert
        ),
        Some((ReleaseDecision::AttemptPayment, GasAmount(0)))
    );

    let change = body(Action::ChangePolicy {
        triplet_index: index(),
        proposed_policy: policy(Delay::Zero, vec![]),
    });
    let PreparedAction::ChangePolicy(next) =
        prepare(&change, Some(&sender), 701, &watcher).unwrap()
    else {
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
fn test_release_after_activation_only_checks_the_new_watchers() {
    let old_address = Address::from([2; 32]);
    let new_address = Address::from([3; 32]);
    let sender = configure(Delay::Zero, vec![old_address]);
    let mut old_watcher = WatcherState::default();
    old_watcher.transition(Delay::TwoHours, 10).unwrap();
    let sender = AccountPolicyState::request(
        Some(&sender),
        policy(Delay::TenMinutes, vec![new_address]),
        index(),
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
    let mut reads = Vec::new();
    assert_eq!(
        release_decision(
            &entry,
            CancelCount(2),
            &sender,
            7_820,
            GasAmount(14_000),
            |id| {
                reads.push(id);
                None
            }
        ),
        Some((ReleaseDecision::AttemptPayment, GasAmount(0)))
    );
    assert_eq!(reads, [new_address]);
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
    let change = body(Action::ChangePolicy {
        triplet_index: index(),
        proposed_policy: policy(delay, watchers),
    });
    let PreparedAction::ChangePolicy(row) =
        prepare(&change, None, 1, &WatcherState::default()).unwrap()
    else {
        unreachable!()
    };
    *row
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
