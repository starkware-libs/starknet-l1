use crate::config::test_support::MAX_PRICE;
use crate::executor::StateFailure;
use crate::release_outcome::{ReleaseEffect, ReleaseListEntry};
use crate::storage::{AccountRecord, StateRow, StateStorage};
use crate::test_world::{
    DAY, FUNDS, HOUR, PRODUCER, REWARD, START, TestAccount, Tx, World, action, alert, capped,
    change, change_policy, fee, fresh, guarded, keeping_change, key, params_with, plain, record,
    tower, transfer, transfers, trivial_change,
};
use crate::tx_execution::{BrokenInvariant, Signers, TxFailure};
use proptest::prelude::*;
use starknet_pq_ledger_core::{
    AccountPolicy, Action, AlertTransitionError, Amount, BoundedVec, CancelCount, Delay, GasAmount,
    GasPrice, LogicalKey, MAX_BLOCK_TIMESTAMP, Metadata, PolicyChangeError, PreparationError,
    SignaturePosition, SignerError, TokenId, Triplet, TripletIndex, TxBodyError,
};

/// A chain on which these have sent their first action: the guardian, an account it guards
/// that names tower 1, and towers 1 and 2. Returns the guardian and the guarded account.
fn guarded_world() -> (World, TestAccount, TestAccount) {
    let guardian = plain(9);
    let alice = guarded(1, &guardian, vec![tower(1).address]);
    let mut world = World::new();
    for configured in [&guardian, &alice, &tower(1), &tower(2)] {
        world.seed_configured(configured);
    }
    (world, guardian, alice)
}

#[test]
fn test_body_checks_precede_nonce_and_account_checks() {
    let mut world = World::new();
    let sender = plain(1);
    for (tx, error) in [
        (
            transfer(&sender, 42, &[(fresh(44), 0)]),
            TxBodyError::ZeroTransferAmount,
        ),
        (
            alert(&sender, 42, Delay::TenMinutes),
            TxBodyError::InvalidAlertLevel,
        ),
    ] {
        assert_eq!(world.failure(START, &tx), TxFailure::Body(error));
    }
}

#[test]
fn test_initial_account_uses_its_address_until_a_complete_change() {
    let mut world = World::new();
    let sender = plain(1);
    world.fund(sender.address);
    let mut payment = transfer(&sender, 0, &[(fresh(44), 7)]);
    let foreign = Signers::from_single_signers(Some(key(9)), None);
    payment.signers = foreign.clone();
    let wrong_key = TxFailure::Preparation(PreparationError::Signers(
        SignerError::UnauthorizedKey(SignaturePosition::Sender(0)),
    ));
    assert_eq!(world.failure(START, &payment), wrong_key);
    let update = change(&sender, 0, plain(9).policy);
    let next = change(&sender, 1, plain(8).policy);
    let mut valid_next = next.clone();
    valid_next.signers = foreign;
    world.apply(START, &[update, valid_next]).unwrap();
    assert_eq!(
        world.in_force(sender.address, START),
        (plain(8).policy, None)
    );
    payment.body.nonce = starknet_pq_ledger_core::Nonce(2);
    assert_eq!(world.failure(START, &payment), wrong_key);
    assert_eq!(world.record(sender.address).cancel_count, CancelCount(2));
}

#[test]
fn test_signed_row_requires_the_guardian_under_its_current_policy() {
    let (mut world, guardian, alice) = guarded_world();
    let payment = transfer(&alice, 1, &[(fresh(55), 1)]);
    assert_eq!(
        world.failure(START, &payment),
        TxFailure::Preparation(PreparationError::Signers(SignerError::GuardianCount {
            expected: 1,
            actual: 0
        }))
    );
    let both = payment.by_both(&guardian);
    assert_eq!(
        world.outcome_at_head(START, &both).unwrap().release_time,
        Some(START + 2 * HOUR)
    );
    world
        .apply(START, &[change(&guardian, 1, plain(8).policy)])
        .unwrap();
    assert_eq!(
        world.failure(START + 1, &both),
        TxFailure::Preparation(PreparationError::Signers(SignerError::UnauthorizedKey(
            SignaturePosition::Guardian(0)
        )))
    );
    world.apply(START + 1, &[both.by_both(&plain(8))]).unwrap();
}

#[test]
fn test_a_guardians_watcher_postpones_its_key_rotation_without_delaying_the_senders_payment() {
    let mut world = World::new();
    let guardian = guarded(9, &plain(12), vec![tower(1).address]);
    let alice = guarded(1, &guardian, vec![]);
    for account in [&guardian, &alice, &tower(1)] {
        world.seed_configured(account);
    }
    world
        .apply(START, &[change(&guardian, 1, plain(8).policy)])
        .unwrap();
    world
        .apply(START + HOUR, &[alert(&tower(1), 1, Delay::TwoDays)])
        .unwrap();
    let payment = transfer(&alice, 1, &[(fresh(55), 1)]).by_both(&guardian);
    assert_eq!(
        world
            .outcome_at_head(START + DAY, &payment)
            .unwrap()
            .release_time,
        Some(START + DAY + 2 * HOUR)
    );
    assert_eq!(
        world.failure(START + 2 * DAY, &payment),
        TxFailure::Preparation(PreparationError::Signers(SignerError::UnauthorizedKey(
            SignaturePosition::Guardian(0)
        )))
    );
}

#[test]
fn test_guardian_recovery_blocks_transfers_and_changes_keys_at_the_deadline() {
    let (mut world, guardian, alice) = guarded_world();
    let recovery = change(&alice, 1, plain(3).policy).by_guardian(&guardian);
    world.apply(START, &[recovery]).unwrap();
    let due = START + 2 * DAY;
    let transfer = transfer(&alice, 2, &[(fresh(5), 20)]).by_both(&guardian);
    assert_eq!(
        world.failure(due - 1, &transfer),
        TxFailure::Preparation(PreparationError::PendingChange)
    );
    assert_eq!(
        world.in_force(alice.address, due - 1),
        (alice.policy, Some(due))
    );
    assert_eq!(world.in_force(alice.address, due), (plain(3).policy, None));
    let mut paid = transfer;
    paid.signers = Signers::from_single_signers(Some(key(3)), None);
    world.apply(due, &[paid]).unwrap();
    assert_eq!(world.balance(fresh(5)), 20);
}

#[test]
fn test_policy_regrowth_cost_starts_when_the_smaller_policy_activates() {
    let mut world = World::new();
    let alice = guarded(1, &plain(9), vec![]);
    world.seed_configured(&alice);
    let smaller = plain(1).policy;
    let growth = u64::try_from(alice.policy.encoded_len() - smaller.encoded_len()).unwrap();
    world.apply(START, &[change(&alice, 1, smaller)]).unwrap();

    // The same signed proposal replaces existing bytes until the shrink takes effect.
    let restore = trivial_change(&alice, 2);
    let due = START + DAY;
    let before = world.check(due - 1, &restore).unwrap();
    let after = world.check(due, &restore).unwrap();
    assert_eq!(after.0, before.0 + growth * (2_048 - 256));
    assert_eq!(world.apply(due, &[restore]).unwrap().gas, [after]);
}

#[test]
fn test_config_replacement_uses_base_delay_then_spacing() {
    let (mut world, guardian, alice) = guarded_world();
    world.apply(START, &[trivial_change(&alice, 1)]).unwrap();
    let equal = trivial_change(&alice, 2);
    assert_eq!(
        world.failure(START + 299, &equal),
        TxFailure::Preparation(PreparationError::ChangePolicy(
            PolicyChangeError::TooEarly {
                allowed_at: START + 300
            }
        ))
    );
    let longer = equal.clone().by_guardian(&guardian);
    assert_eq!(
        world.failure(START + 300, &longer),
        TxFailure::Preparation(PreparationError::ChangePolicy(
            PolicyChangeError::LongerDelay {
                previous: Delay::OneDay,
                proposed: Delay::TwoDays
            }
        ))
    );
    world
        .apply(
            START + 300,
            &[equal, trivial_change(&alice, 3).by_both(&guardian)],
        )
        .unwrap();
    assert_eq!(
        world.in_force(alice.address, START + 300).1,
        Some(START + 300 + 2 * HOUR)
    );
    assert_eq!(world.nonce(alice.address), 4);
}

#[test]
fn test_empty_transfers_spend_the_nonce_and_fee_at_inclusion_and_obey_alerts() {
    let mut world = World::new();
    let owner = watched();
    let watcher = tower(2);
    world.seed_configured(&owner);
    world.seed_configured(&watcher);
    let delayed_transfer = transfer(&owner, 2, &[]);
    let delayed_hash = delayed_transfer.tx_hash();
    let initial_balance = world.balance(owner.address);
    let block = world
        .apply(
            START,
            &[
                transfer(&owner, 1, &[]),
                alert(&watcher, 1, Delay::TwoHours),
                delayed_transfer,
            ],
        )
        .unwrap();
    let [immediate_gas, _, delayed_gas] = block.gas.as_slice() else {
        panic!("expected two transfers and an alert");
    };
    assert_eq!(*immediate_gas, GasAmount(62_812));
    assert_eq!(*delayed_gas, GasAmount(112_812));
    let balance_after_fees = initial_balance - fee(*immediate_gas) - fee(*delayed_gas);
    assert_eq!(world.balance(owner.address), balance_after_fees);
    assert_eq!(world.nonce(owner.address), 3);
    let due = START + 2 * HOUR;
    assert_eq!(release_times(&world), [due]);
    let release = world.apply(due, &[]).unwrap();
    assert_eq!(
        release.releases,
        [ReleaseListEntry {
            tx_hash: delayed_hash,
            effect: ReleaseEffect::Released,
        }]
    );
    assert_eq!(world.balance(owner.address), balance_after_fees);
    assert_eq!(world.nonce(owner.address), 3);
    assert!(world.queue().is_empty());
}

#[test]
fn test_only_the_first_credit_in_a_block_pays_for_the_new_account() {
    let mut world = World::new();
    let alice = plain(1);
    world.seed_configured(&alice);
    let recipient = fresh(20);
    let payments = [
        transfer(&alice, 1, &[(recipient, 7)]),
        transfer(&alice, 2, &[(recipient, 8)]),
    ];
    let block = world.apply(START, &payments).unwrap();
    assert_eq!(block.gas, [GasAmount(1_060_580), GasAmount(60_580)]);
    assert_eq!(world.balance(recipient), 15);
    world.revert(&block);
    assert_eq!(world.balance(recipient), 0);
    assert_eq!(world.check(START, &payments[0]), Ok(GasAmount(1_060_580)));
}

#[test]
fn test_a_credit_past_a_u128_is_the_state_s_broken_rule() {
    let mut world = World::new();
    let alice = plain(1);
    world.seed_configured(&alice);
    let recipient = fresh(20);
    // No network's supply reaches this balance. It is seeded, as in a state that broke its rule.
    world.set_balance(recipient, u128::MAX);
    let payment = transfer(&alice, 1, &[(recipient, 1)]);
    assert_eq!(
        world.failure(START, &payment),
        TxFailure::BrokenInvariant(BrokenInvariant::CreditOverflow { recipient })
    );
}

#[test]
fn test_two_thousand_standard_payments_and_releases_use_separate_budgets() {
    let mut world = World::new();
    let mut owner = plain(1);
    let keys = vec![key(1), key(2), key(3)];
    let logical_keys = keys
        .iter()
        .map(|k| LogicalKey::new(k.clone(), None).unwrap())
        .collect();
    let signers = Signers::new(
        BoundedVec::new(keys).unwrap(),
        BoundedVec::new(vec![]).unwrap(),
    )
    .unwrap();
    owner.policy = AccountPolicy::new(
        BoundedVec::new(logical_keys).unwrap(),
        BoundedVec::new(vec![
            Triplet::new(false, 3, Delay::Zero).unwrap(),
            Triplet::new(false, 3, Delay::TwoHours).unwrap(),
        ])
        .unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![tower(1).address]).unwrap(),
        None,
        None,
    )
    .unwrap();
    world.seed_configured(&owner);
    world.set_balance(owner.address, 10_000_000_000);
    let recipients = [(fresh(10), 1), (fresh(11), 1)];
    for (id, _) in recipients {
        world.fund(id);
    }
    let payment = |nonce| {
        let mut tx = transfer(&owner, nonce, &recipients);
        tx.signers = signers.clone();
        tx
    };
    // Two earlier blocks each have room for 1,000 queued requests. Their deadlines coincide.
    for first in [1, 1_001] {
        let requests: Vec<_> = (first..first + 1_000)
            .map(|nonce| {
                let mut tx = payment(nonce);
                let Action::Transfer { triplet_index, .. } = &mut tx.body.action else {
                    unreachable!()
                };
                *triplet_index = TripletIndex::new(1).unwrap();
                tx
            })
            .collect();
        let queued = world.apply(START, &requests).unwrap();
        assert_eq!(queued.header.gas_used, GasAmount(298_828_000));
    }
    let due = START + 2 * HOUR;
    world.params = params_with(GasAmount(39_999_999));
    assert_eq!(world.header_of(due, &[]).releases.len(), 1_999);
    world.params = params_with(GasAmount(40_000_000));
    let payments: Vec<_> = (2_001..=4_000).map(payment).collect();
    let block = world.apply(due, &payments).unwrap();
    assert_eq!(block.header.gas_used, GasAmount(357_656_000));
    assert_eq!(block.releases.len(), 2_000);
    assert!(
        block
            .releases
            .iter()
            .all(|r| r.effect == ReleaseEffect::Released)
    );
    assert!(world.queue().is_empty());
    assert_eq!(world.balance(fresh(10)), FUNDS + 4_000);
    world.revert(&block);
    assert_eq!(world.queue().len(), 2_000);
    assert_eq!(world.balance(fresh(10)), FUNDS);
}

#[test]
fn test_delayed_payments_charge_only_the_fee_and_check_funds_at_release() {
    let (mut world, guardian, alice) = guarded_world();
    let recipient = fresh(20);
    let payment = transfer(&alice, 1, &[(recipient, FUNDS)]).by_both(&guardian);
    let gas = world.check(START, &payment).unwrap();
    // Two signing keys, a guardian, one watchtower, one new recipient and a delayed credit.
    assert_eq!(gas, GasAmount(1_206_320));
    world.set_balance(alice.address, fee(gas) - 1);
    assert_eq!(world.failure(START, &payment), TxFailure::Balance);
    world.set_balance(alice.address, fee(gas));
    world.apply(START, &[payment]).unwrap();
    assert_eq!(world.balance(alice.address), 0);
    let due = START + 2 * HOUR;
    let drop = world.apply(due, &[]).unwrap();
    assert_eq!(
        drop.releases[0].effect,
        ReleaseEffect::DroppedInsufficientFunds
    );
    assert_eq!(world.balance(recipient), 0);
    world.revert(&drop);
    world.set_balance(alice.address, FUNDS);
    assert_eq!(
        world.apply(due, &[]).unwrap().releases[0].effect,
        ReleaseEffect::Released
    );
    assert_eq!(world.balance(recipient), FUNDS);
}

/// [`guarded_world`] with the guarded account's waiting fees capped at `delayed_fee_cap`.
fn capped_world(delayed_fee_cap: Amount) -> (World, TestAccount, TestAccount) {
    let (mut world, guardian, alice) = guarded_world();
    let alice = capped(alice, delayed_fee_cap);
    world.seed_configured(&alice);
    (world, guardian, alice)
}

/// A payment of the guarded account, which waits two hours, to an account with a record.
fn waiting_payment(alice: &TestAccount, guardian: &TestAccount, nonce: u64) -> Tx {
    transfer(alice, nonce, &[(guardian.address, 5)]).by_both(guardian)
}

/// The fee of [`waiting_payment`].
fn waiting_payment_fee() -> u128 {
    let (world, guardian, alice) = guarded_world();
    fee(world
        .check(START, &waiting_payment(&alice, &guardian, 1))
        .unwrap())
}

#[test]
fn test_waiting_transfers_fill_the_fee_cap_exactly_and_one_unit_more_is_refused() {
    let payment_fee = waiting_payment_fee();
    let (mut world, guardian, alice) = capped_world(Amount(2 * payment_fee));
    world
        .apply(
            START,
            &[
                waiting_payment(&alice, &guardian, 1),
                waiting_payment(&alice, &guardian, 2),
            ],
        )
        .unwrap();
    assert_eq!(
        world.record(alice.address).waiting_fees,
        Amount(2 * payment_fee)
    );
    assert_eq!(
        world.failure(START + 1, &waiting_payment(&alice, &guardian, 3)),
        TxFailure::DelayedFeeCapExceeded
    );

    let (mut world, guardian, alice) = capped_world(Amount(2 * payment_fee - 1));
    world
        .apply(START, &[waiting_payment(&alice, &guardian, 1)])
        .unwrap();
    assert_eq!(
        world.failure(START + 1, &waiting_payment(&alice, &guardian, 2)),
        TxFailure::DelayedFeeCapExceeded
    );
}

#[test]
fn test_a_policy_change_frees_the_fee_cap_at_its_request_and_blocks_transfers_until_due() {
    let payment_fee = waiting_payment_fee();
    let (mut world, guardian, alice) = capped_world(Amount(payment_fee));
    world
        .apply(START, &[waiting_payment(&alice, &guardian, 1)])
        .unwrap();
    // The owner's change waits a day.
    world
        .apply(START + 1, &[trivial_change(&alice, 2)])
        .unwrap();
    assert_eq!(world.record(alice.address).waiting_fees, Amount(0));
    let payment = waiting_payment(&alice, &guardian, 3);
    assert_eq!(
        world.failure(START + DAY, &payment),
        TxFailure::Preparation(PreparationError::PendingChange)
    );
    world.apply(START + 1 + DAY, &[payment]).unwrap();
    assert_eq!(
        world.record(alice.address).waiting_fees,
        Amount(payment_fee)
    );
}

#[test]
fn test_a_change_that_cancels_replaces_one_that_keeps_and_is_not_replaced_by_one() {
    let payment_fee = waiting_payment_fee();
    let (mut world, guardian, alice) = guarded_world();
    let counted = |world: &World| {
        let record = world.record(alice.address);
        (record.cancel_count, record.waiting_fees)
    };
    world
        .apply(START, &[waiting_payment(&alice, &guardian, 1)])
        .unwrap();
    assert_eq!(counted(&world), (CancelCount(0), Amount(payment_fee)));

    // The owner's change waits a day, and each replaces the one before it five minutes
    // later. One that keeps transfers leaves the count and the fees, and takes a new transfer.
    let keeping = |nonce| keeping_change(&alice, nonce, alice.policy.clone());
    world.apply(START + 1, &[keeping(2)]).unwrap();
    assert_eq!(counted(&world), (CancelCount(0), Amount(payment_fee)));
    world
        .apply(START + 2, &[waiting_payment(&alice, &guardian, 3)])
        .unwrap();
    assert_eq!(counted(&world), (CancelCount(0), Amount(2 * payment_fee)));

    // One that cancels drops both transfers and refuses another.
    world
        .apply(START + 301, &[trivial_change(&alice, 4)])
        .unwrap();
    assert_eq!(counted(&world), (CancelCount(1), Amount(0)));
    assert_eq!(
        world.failure(START + 302, &waiting_payment(&alice, &guardian, 5)),
        TxFailure::Preparation(PreparationError::PendingChange)
    );

    // One that keeps cannot replace it, from the second an equal delay may: the stop
    // holds, and transfers stay refused.
    assert_eq!(
        world.failure(START + 601, &keeping(5)),
        TxFailure::Preparation(PreparationError::ChangePolicy(
            PolicyChangeError::StopActionsRequired
        ))
    );
    assert_eq!(counted(&world), (CancelCount(1), Amount(0)));
    assert_eq!(
        world.failure(START + 602, &waiting_payment(&alice, &guardian, 5)),
        TxFailure::Preparation(PreparationError::PendingChange)
    );

    // The two canceled transfers are dropped unpaid. A transfer is taken again once the
    // change that canceled is in force, a day after its request, and only that one is paid.
    let paid_before = world.balance(guardian.address);
    world.apply(START + 2 + 2 * HOUR, &[]).unwrap();
    assert_eq!(world.queue(), vec![]);
    let in_force = START + 301 + DAY;
    world
        .apply(in_force, &[waiting_payment(&alice, &guardian, 5)])
        .unwrap();
    assert_eq!(counted(&world), (CancelCount(1), Amount(payment_fee)));
    assert_eq!(world.balance(guardian.address), paid_before);
    world.apply(in_force + 2 * HOUR, &[]).unwrap();
    assert_eq!(world.queue(), vec![]);
    assert_eq!(world.balance(guardian.address), paid_before + 5);
    assert_eq!(counted(&world), (CancelCount(1), Amount(0)));
}

#[test]
fn test_a_pending_change_refuses_immediate_and_delayed_transfers_only_if_it_cancels_them() {
    let mut owner = plain(1);
    owner.policy = AccountPolicy::new(
        BoundedVec::new(owner.policy.keys().to_vec()).unwrap(),
        BoundedVec::new(vec![
            Triplet::new(false, 1, Delay::TwoHours).unwrap(),
            Triplet::INITIAL,
        ])
        .unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, Delay::OneDay).unwrap()]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        None,
        None,
    )
    .unwrap();
    let recipient = fresh(20);
    let delayed = |nonce| transfer(&owner, nonce, &[(recipient, 5)]);
    let immediate = |nonce| {
        action(
            &owner,
            nonce,
            Action::Transfer {
                triplet_index: TripletIndex::new(1).unwrap(),
                token_id: TokenId::Strk,
                transfers: transfers(&[(recipient, 7)]),
            },
        )
    };

    // Under a change that cancels, neither is taken until the change is due.
    let mut world = World::new();
    world.seed_configured(&owner);
    world.apply(START, &[trivial_change(&owner, 1)]).unwrap();
    for payment in [delayed(2), immediate(2)] {
        assert_eq!(
            world.failure(START + DAY - 1, &payment),
            TxFailure::Preparation(PreparationError::PendingChange)
        );
    }
    world.apply(START + DAY, &[immediate(2)]).unwrap();
    assert_eq!(world.balance(recipient), 7);

    // Under one that keeps transfers, both are taken as the policy in force has them: one
    // is paid at once and the other waits.
    let mut world = World::new();
    world.seed_configured(&owner);
    world
        .apply(START, &[keeping_change(&owner, 1, owner.policy.clone())])
        .unwrap();
    world
        .apply(START + DAY - 1, &[immediate(2), delayed(3)])
        .unwrap();
    assert_eq!(world.balance(recipient), 7);
    assert_eq!(release_times(&world), [START + DAY - 1 + 2 * HOUR]);
    // The change is in force by then, and the transfer it kept is paid.
    world.apply(START + DAY - 1 + 2 * HOUR, &[]).unwrap();
    assert_eq!(world.balance(recipient), 12);
}

#[test]
fn test_an_immediate_change_drops_the_waiting_transfers_only_if_it_cancels_them() {
    let mut owner = plain(1);
    owner.policy = AccountPolicy::new(
        BoundedVec::new(owner.policy.keys().to_vec()).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, Delay::TwoHours).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        None,
        None,
    )
    .unwrap();
    let recipient = fresh(20);
    for (stop_actions, paid) in [(false, 5), (true, 0)] {
        let mut world = World::new();
        world.seed_configured(&owner);
        let queued = world
            .apply(START, &[transfer(&owner, 1, &[(recipient, 5)])])
            .unwrap();
        let waiting_fees = Amount(fee(queued.gas[0]));
        let change = change_policy(&owner, 2, stop_actions, owner.policy.clone());
        world.apply(START + 1, &[change]).unwrap();
        assert_eq!(
            world.record(owner.address).waiting_fees,
            if stop_actions {
                Amount(0)
            } else {
                waiting_fees
            }
        );
        // The change is in force at once, so a transfer is taken after either.
        world
            .apply(START + 2, &[transfer(&owner, 3, &[(recipient, 1)])])
            .unwrap();
        world.apply(START + 2 * HOUR, &[]).unwrap();
        assert_eq!(world.balance(recipient), paid, "{stop_actions}");
        world.apply(START + 2 + 2 * HOUR, &[]).unwrap();
        assert_eq!(world.balance(recipient), paid + 1, "{stop_actions}");
        assert_eq!(world.record(owner.address).waiting_fees, Amount(0));
    }
}

#[test]
fn test_the_cancel_count_reaches_its_maximum_then_refuses_another_change() {
    let mut world = World::new();
    let sender = plain(1);
    world.seed(vec![StateRow::Account(
        sender.address,
        AccountRecord {
            cancel_count: CancelCount(u32::MAX - 1),
            ..record(FUNDS, 0)
        },
    )]);
    world.apply(START, &[trivial_change(&sender, 0)]).unwrap();
    assert_eq!(
        world.record(sender.address).cancel_count,
        CancelCount(u32::MAX)
    );
    assert_eq!(
        world.failure(START, &trivial_change(&sender, 1)),
        TxFailure::CancelCountOverflow
    );
}

#[test]
fn test_a_changed_fee_cap_applies_once_its_policy_is_in_force() {
    let payment_fee = waiting_payment_fee();
    let (mut world, guardian, alice) = capped_world(Amount(payment_fee));
    let lowered = capped(alice.clone(), Amount(payment_fee - 1)).policy;
    world.apply(START, &[change(&alice, 1, lowered)]).unwrap();
    assert_eq!(
        world.failure(START + DAY, &waiting_payment(&alice, &guardian, 2)),
        TxFailure::DelayedFeeCapExceeded
    );

    let (mut world, guardian, alice) = capped_world(Amount(payment_fee - 1));
    assert_eq!(
        world.failure(START, &waiting_payment(&alice, &guardian, 1)),
        TxFailure::DelayedFeeCapExceeded
    );
    let raised = capped(alice.clone(), Amount(payment_fee)).policy;
    world.apply(START, &[change(&alice, 1, raised)]).unwrap();
    world
        .apply(START + DAY, &[waiting_payment(&alice, &guardian, 2)])
        .unwrap();
    assert_eq!(
        world.record(alice.address).waiting_fees,
        Amount(payment_fee)
    );
}

#[test]
fn test_beside_a_waiting_transfer_only_a_policy_change_moves_the_waiting_fees() {
    let mut owner = plain(1);
    owner.policy = AccountPolicy::new(
        BoundedVec::new(owner.policy.keys().to_vec()).unwrap(),
        BoundedVec::new(vec![
            Triplet::new(false, 1, Delay::TwoHours).unwrap(),
            Triplet::INITIAL,
        ])
        .unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        Some(1),
    )
    .unwrap();
    let mut world = World::new();
    world.seed_configured(&owner);
    let recipient = fresh(20);
    let queued = world
        .apply(START, &[transfer(&owner, 1, &[(recipient, 5)])])
        .unwrap();
    let waiting_fees = Amount(fee(queued.gas[0]));
    assert_eq!(world.record(owner.address).waiting_fees, waiting_fees);

    let immediate = action(
        &owner,
        2,
        Action::Transfer {
            triplet_index: TripletIndex::new(1).unwrap(),
            token_id: TokenId::Strk,
            transfers: transfers(&[(recipient, 7)]),
        },
    );
    world.apply(START + 1, &[immediate]).unwrap();
    assert_eq!(world.balance(recipient), 7);
    assert_eq!(world.record(owner.address).waiting_fees, waiting_fees);

    world
        .apply(START + 2, &[alert(&owner, 3, Delay::TwoHours)])
        .unwrap();
    assert_eq!(world.record(owner.address).waiting_fees, waiting_fees);

    // This change takes effect at once and still cancels the waiting transfer.
    world
        .apply(START + 3, &[trivial_change(&owner, 4)])
        .unwrap();
    assert_eq!(world.record(owner.address).waiting_fees, Amount(0));
}

#[test]
fn test_a_payment_with_no_delay_counts_toward_the_fee_cap_only_when_an_alert_delays_it() {
    let watcher = tower(2);
    let owner = capped(watched(), Amount(1));
    let mut world = World::new();
    world.seed_configured(&watcher);
    world.seed_configured(&owner);
    let payment = |nonce| transfer(&owner, nonce, &[(watcher.address, 5)]);
    world.apply(START, &[payment(1)]).unwrap();
    assert_eq!(world.record(owner.address).waiting_fees, Amount(0));
    world
        .apply(START + 1, &[alert(&watcher, 1, Delay::TwoHours)])
        .unwrap();
    assert_eq!(
        world.failure(START + 2, &payment(2)),
        TxFailure::DelayedFeeCapExceeded
    );
    // The cap limits no policy change, even one that the alert delays.
    world
        .apply(START + 2, &[trivial_change(&owner, 2)])
        .unwrap();
}

#[test]
fn test_metadata_changes_only_the_hash_and_the_fee() {
    let mut world = World::new();
    let sender = plain(1);
    world.fund(sender.address);
    let ordinary = transfer(&sender, 0, &[(fresh(20), 42)]);
    let mut marked = ordinary.clone();
    marked.body.metadata = Some(Metadata([7; 32]));
    assert_ne!(marked.tx_hash(), ordinary.tx_hash());
    let first = world.apply(START, &[ordinary]).unwrap();
    world.revert(&first);
    let second = world.apply(START, &[marked]).unwrap();
    assert_eq!(first.gas_sum() + 32 * 16, second.gas_sum());
    assert_eq!(
        world.balance(sender.address),
        FUNDS - fee(second.gas[0]) - 42
    );
    assert_eq!(world.balance(fresh(20)), 42);
    assert_eq!(world.policy_state(sender.address), None);
}

#[test]
fn test_alerts_require_explicit_opt_in_strict_increases_and_timed_lowering() {
    let owner = plain(1);
    let watcher = tower(1);
    let mut world = World::new();
    world.fund(owner.address);
    world.seed_configured(&watcher);
    assert_eq!(
        world.failure(START, &alert(&owner, 0, Delay::OneDay)),
        TxFailure::Preparation(PreparationError::Signers(SignerError::WatcherDisabled))
    );
    world
        .apply(START, &[alert(&watcher, 1, Delay::TwoHours)])
        .unwrap();
    assert_eq!(
        world.failure(START + 1, &alert(&watcher, 2, Delay::TwoHours)),
        TxFailure::Preparation(PreparationError::Alert(AlertTransitionError::Unchanged {
            level: Delay::TwoHours
        }))
    );
    world
        .apply(START + 1, &[alert(&watcher, 2, Delay::OneDay)])
        .unwrap();
    let lower = alert(&watcher, 3, Delay::Zero);
    assert_eq!(
        world.failure(START + DAY, &lower),
        TxFailure::Preparation(PreparationError::Alert(AlertTransitionError::TooEarly {
            lowering_allowed_at: START + DAY + 1
        }))
    );
    world.apply(START + DAY + 1, &[lower]).unwrap();
    let row = world.storage.watcher(watcher.address);
    assert_eq!(row.current(), None);
    assert_eq!(row.history().increases().len(), 2);
}

#[test]
fn test_an_alert_applies_only_to_later_payments_in_its_block() {
    let watcher = tower(2);
    let owner = watched();
    let mut world = World::new();
    world.seed_configured(&watcher);
    world.seed_configured(&owner);
    let block = world
        .apply(
            START,
            &[
                transfer(&owner, 1, &[(fresh(20), 5)]),
                alert(&watcher, 1, Delay::TwoHours),
                transfer(&owner, 2, &[(fresh(21), 7)]),
            ],
        )
        .unwrap();
    assert_eq!(
        block.gas,
        [
            GasAmount(1_064_580),
            GasAmount(63_764),
            GasAmount(1_149_580)
        ]
    );
    assert_eq!(world.balance(fresh(20)), 5);
    assert_eq!(world.balance(fresh(21)), 0);
    assert_eq!(release_times(&world), [START + 2 * HOUR]);
}

#[test]
fn test_guardian_history_and_sender_delay_pay_once_for_a_shared_watcher() {
    let mut world = World::new();
    let guardian = watched();
    let watcher = tower(2);
    let shared = guarded(1, &guardian, vec![watcher.address]);
    let separate = guarded(3, &guardian, vec![tower(1).address]);
    for account in [&guardian, &watcher, &shared, &separate] {
        world.seed_configured(account);
    }
    let payment = |sender| transfer(sender, 1, &[]).by_both(&guardian);
    // No history is needed before the guardian has a pending proposal.
    let base = world.check(START, &payment(&separate)).unwrap();
    world
        .apply(
            START,
            &[
                alert(&watcher, 1, Delay::TwoHours),
                trivial_change(&guardian, 1),
            ],
        )
        .unwrap();
    assert_eq!(world.check(START, &payment(&shared)), Ok(base));
    // At the cutoff the guardian's history can no longer affect activation.
    let cutoff = START + Delay::TwoWeeks.seconds();
    for now in [START, cutoff - 1] {
        assert_eq!(
            world.check(now, &payment(&separate)),
            Ok(GasAmount(base.0 + 4_000))
        );
    }
    assert_eq!(world.check(cutoff, &payment(&separate)), Ok(base));
}

#[test]
fn test_disabling_a_watcher_preserves_its_alert_until_an_authorized_clear() {
    let watcher = tower(2);
    let owner = watched();
    let mut world = World::new();
    world.seed_configured(&watcher);
    world.seed_configured(&owner);
    world
        .apply(START, &[alert(&watcher, 1, Delay::TwoHours)])
        .unwrap();
    let raised = world.storage.watcher(watcher.address).current();
    let disabled = AccountPolicy::single_key(watcher.key.clone());
    world
        .apply(START + 1, &[change(&watcher, 2, disabled)])
        .unwrap();
    assert_eq!(
        world.failure(START + DAY, &alert(&watcher, 3, Delay::Zero)),
        TxFailure::Preparation(PreparationError::Signers(SignerError::WatcherDisabled))
    );
    world
        .apply(START + DAY, &[transfer(&owner, 1, &[(fresh(20), 5)])])
        .unwrap();
    assert_eq!(release_times(&world), [START + DAY + 2 * HOUR]);
    world
        .apply(START + DAY + 1, &[trivial_change(&watcher, 3)])
        .unwrap();
    assert_eq!(world.storage.watcher(watcher.address).current(), raised);
    world
        .apply(START + DAY + 2, &[alert(&watcher, 4, Delay::Zero)])
        .unwrap();
    assert_eq!(world.storage.watcher(watcher.address).current(), None);
}

#[test]
fn test_watcher_can_delay_an_immediate_transfer_and_a_policy_change() {
    let mut world = World::new();
    let watcher = tower(2);
    let owner = watched();
    world.seed_configured(&watcher);
    world.seed_configured(&owner);
    world
        .apply(
            START,
            &[
                alert(&watcher, 1, Delay::TwoWeeks),
                transfer(&owner, 1, &[(fresh(20), 200)]),
                trivial_change(&owner, 2),
            ],
        )
        .unwrap();
    let deadline = START + 14 * DAY;
    assert_eq!(world.queue()[0].0.release_time, deadline);
    assert_eq!(
        world.in_force(owner.address, deadline - 1).1,
        Some(deadline)
    );
    assert_eq!(world.in_force(owner.address, deadline).1, None);
    assert_eq!(
        world.apply(deadline, &[]).unwrap().releases[0].effect,
        ReleaseEffect::DroppedCanceled
    );
}

#[test]
fn test_an_alert_can_extend_a_pending_change_only_before_it_activates() {
    for offset in [2 * HOUR - 1, 2 * HOUR] {
        let (mut world, guardian, alice) = guarded_world();
        world
            .apply(
                START,
                &[change(&alice, 1, plain(4).policy).by_both(&guardian)],
            )
            .unwrap();
        world
            .apply(START + offset, &[alert(&tower(1), 1, Delay::OneDay)])
            .unwrap();
        let expected = if offset == 2 * HOUR {
            None
        } else {
            Some(START + DAY)
        };
        assert_eq!(world.in_force(alice.address, START + 2 * HOUR).1, expected);
    }
}

#[test]
fn price_bounds_apply_to_transfers_and_changes_but_alerts_only_have_a_floor() {
    let (mut world, guardian, alice) = guarded_world();
    world.set_balance(alice.address, 2_000_000 * MAX_PRICE);
    for mut tx in [
        trivial_change(&alice, 1),
        transfer(&alice, 1, &[]).by_both(&guardian),
        transfer(&alice, 1, &[(fresh(5), 1)]).by_both(&guardian),
    ] {
        tx.body.price = GasPrice(MAX_PRICE + 1);
        assert_eq!(world.failure(START, &tx), TxFailure::PriceAboveMaximum);
        tx.body.price = GasPrice(MAX_PRICE);
        world.check(START, &tx).unwrap();
        tx.body.price = GasPrice(0);
        assert_eq!(world.failure(START, &tx), TxFailure::PriceBelowMinimum);
    }
    let mut tx = alert(&tower(1), 1, Delay::OneWeek);
    tx.body.price = GasPrice(0);
    assert_eq!(world.failure(START, &tx), TxFailure::PriceBelowMinimum);
    tx.body.price = GasPrice(MAX_PRICE + 1);
    world.check(START, &tx).unwrap();
}

fn release_times(world: &World) -> Vec<u64> {
    world
        .queue()
        .into_iter()
        .map(|(key, _)| key.release_time)
        .collect()
}

fn watched() -> TestAccount {
    let mut owner = plain(2);
    let rows = BoundedVec::new(vec![Triplet::INITIAL]).unwrap();
    owner.policy = AccountPolicy::new(
        BoundedVec::new(owner.policy.keys().to_vec()).unwrap(),
        rows.clone(),
        rows,
        None,
        BoundedVec::new(vec![tower(2).address]).unwrap(),
        Some(1),
        None,
    )
    .unwrap();
    owner
}

#[test]
fn test_nothing_executes_past_the_last_timestamp_a_block_may_carry() {
    let past_bound = TxFailure::TimestampPastBound {
        timestamp: MAX_BLOCK_TIMESTAMP + 1,
    };
    // Each action that computes a due time: at the last timestamp it is judged as at any
    // other, and one second later it is refused before any rule reads the state.
    let (mut world, guardian, alice) = guarded_world();
    let waits = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    let by_owner = trivial_change(&alice, 1);
    let by_both = trivial_change(&alice, 1).by_both(&guardian);
    for tx in [&waits, &by_owner, &by_both] {
        world.check(MAX_BLOCK_TIMESTAMP, tx).unwrap();
        assert_eq!(world.check(MAX_BLOCK_TIMESTAMP + 1, tx), Err(past_bound));
    }
    let mut watchtowers = World::new();
    watchtowers.seed_configured(&tower(1));
    let raise = alert(&tower(1), 1, Delay::OneWeek);
    watchtowers.check(MAX_BLOCK_TIMESTAMP, &raise).unwrap();
    assert_eq!(
        watchtowers.check(MAX_BLOCK_TIMESTAMP + 1, &raise),
        Err(past_bound)
    );
    // A block stamped past the bound fails in its release phase, the first thing it runs,
    // and writes nothing; one stamped at the bound applies, and its transfer is due in a
    // `u64`.
    let rows_before = world.storage.state_rows();
    assert_eq!(
        world.apply(MAX_BLOCK_TIMESTAMP + 1, &[]).map(|_| ()),
        Err(StateFailure::Release {
            failure: past_bound
        })
    );
    assert_eq!(world.storage.state_rows(), rows_before);
    world.apply(MAX_BLOCK_TIMESTAMP, &[waits]).unwrap();
    assert_eq!(
        world.queue()[0].0.release_time,
        MAX_BLOCK_TIMESTAMP + 2 * HOUR
    );
}

#[test]
fn inclusion_pays_the_full_signed_fee_to_the_reward_address() {
    let carol = plain(3);
    let mut world = World::new();
    world.seed_configured(&carol);
    let tx = trivial_change(&carol, 1);
    let applied = world.apply(START, &[tx]).unwrap();
    let paid = fee(applied.gas[0]);
    assert_eq!(world.balance(carol.address), FUNDS - paid);
    assert_eq!(world.balance(PRODUCER), REWARD + paid);
}

// Blocks of generated actions: the properties of `.claude/rules/testing.md` on this ledger.

/// One action a generated block may hold. Its nonce and its signers are set when the block
/// is built, from the state.
#[derive(Clone, Debug)]
enum GeneratedAction {
    /// A transfer of the account with this index among [`actors`], of `amount`, to a new
    /// address or to one that has a record.
    Transfer {
        sender_index: usize,
        amount: u128,
        to_new_address: bool,
    },
    /// Resubmit the same policy or replace it with a single key, canceling the transfers
    /// that wait or keeping them.
    Change {
        sender_index: usize,
        replace: bool,
        stop_actions: bool,
        by_both: bool,
    },
    /// An alert of the tower with this number.
    Alert { tower_number: u8, level: Delay },
}

fn arbitrary_action() -> impl Strategy<Value = GeneratedAction> {
    prop_oneof![
        4 => (0usize..3, 1u128..5_000, any::<bool>()).prop_map(
            |(sender_index, amount, to_new_address)| GeneratedAction::Transfer {
                sender_index,
                amount,
                to_new_address,
            }
        ),
        2 => (0usize..3, any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(sender_index, replace, stop_actions, by_both)| GeneratedAction::Change {
                sender_index,
                replace,
                stop_actions,
                by_both,
            }
        ),
        1 => (1u8..=2, proptest::sample::select(vec![Delay::Zero,Delay::TwoHours,Delay::OneDay,Delay::OneWeek]))
            .prop_map(|(tower_number, level)| GeneratedAction::Alert { tower_number, level }),
    ]
}

/// A generated block: how long after the block before it is stamped, and its actions.
fn arbitrary_block() -> impl Strategy<Value = (u64, Vec<GeneratedAction>)> {
    (
        // Timestamps fall on both sides of the times at which something is due.
        proptest::sample::select(vec![1, HOUR, 2 * HOUR - 1, 2 * HOUR, DAY, 2 * DAY]),
        proptest::collection::vec(arbitrary_action(), 0..5),
    )
}

/// The most that the waiting transfers of the first of the [`actors`] may have paid in fees:
/// two payments to new addresses and a few to the guardian.
const GENERATED_FEE_CAP: Amount = Amount(12_000_000);

/// The accounts that act in a generated chain: one with a guardian that names tower 1, one
/// with no delay that names tower 2, and one with no delay and no watchtower.
fn actors() -> (TestAccount, [TestAccount; 3]) {
    let guardian = plain(9);
    let senders = [
        capped(
            guarded(1, &guardian, vec![tower(1).address]),
            GENERATED_FEE_CAP,
        ),
        watched(),
        plain(3),
    ];
    (guardian, senders)
}

/// A chain on which the [`actors`] and towers 1 and 2 have sent their first action.
fn generated_world(block_release_gas_limit: GasAmount) -> World {
    let (guardian, senders) = actors();
    let mut world = World::on(params_with(block_release_gas_limit));
    world.seed_configured(&guardian);
    for configured in senders.iter().chain(&[tower(1), tower(2)]) {
        world.seed_configured(configured);
    }
    world
}

/// One range per chain, above the actor seeds and below the towers'. A delayed transfer
/// consumes a seed even while its recipient has no account row.
const NEW_ADDRESS_SEEDS: std::ops::Range<u8> = 0x10..0xa0;

/// `generated` as a transaction of its sender at `nonce`, with the signers its account's
/// policy asks for.
fn generated_tx(generated: &GeneratedAction, nonce: u64, seeds: &mut std::ops::Range<u8>) -> Tx {
    let (guardian, senders) = actors();
    match generated {
        GeneratedAction::Transfer {
            sender_index,
            amount,
            to_new_address,
        } => {
            let recipient = if *to_new_address {
                fresh(seeds.next().expect("at most 13 blocks of four actions"))
            } else {
                guardian.address
            };
            let tx = transfer(&senders[*sender_index], nonce, &[(recipient, *amount)]);
            if *sender_index == 0 {
                tx.by_both(&guardian)
            } else {
                tx
            }
        }
        GeneratedAction::Change {
            sender_index,
            replace,
            stop_actions,
            by_both,
        } => {
            let sender = &senders[*sender_index];
            let proposed_policy = if *replace {
                AccountPolicy::single_key(sender.key.clone())
            } else {
                sender.policy.clone()
            };
            let tx = change_policy(sender, nonce, *stop_actions, proposed_policy);
            if *sender_index == 0 && *by_both {
                tx.by_both(&guardian)
            } else {
                tx
            }
        }
        GeneratedAction::Alert {
            tower_number,
            level,
        } => alert(&tower(*tower_number), nonce, *level),
    }
}

/// The transactions of `actions` that a block stamped `now` on the head of `world` holds:
/// each is kept if it is valid after the ones kept before it.
fn valid_txs(
    world: &World,
    now: u64,
    actions: &[GeneratedAction],
    seeds: &mut std::ops::Range<u8>,
) -> Vec<Tx> {
    let (_, senders) = actors();
    let mut txs: Vec<Tx> = Vec::new();
    for generated in actions {
        let sender = match generated {
            GeneratedAction::Transfer { sender_index, .. }
            | GeneratedAction::Change { sender_index, .. } => senders[*sender_index].address,
            GeneratedAction::Alert { tower_number, .. } => tower(*tower_number).address,
        };
        let num_kept_of_sender = txs.iter().filter(|tx| tx.body.sender == sender).count();
        let nonce = world.nonce(sender) + u64::try_from(num_kept_of_sender).unwrap();
        txs.push(generated_tx(generated, nonce, seeds));
        let (_, gas) = world.releases_and_gas(now, &txs);
        if gas.len() < txs.len() {
            txs.pop();
        }
    }
    txs
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Applying blocks and undoing them leaves the state exactly as it was, with a queue,
    /// reschedules, alerts and policy changes in the blocks. Each block changes the total
    /// supply by its reward: releases move amounts and create or
    /// destroy none. A policy that is in force stays in force in every later block until the
    /// account's next change is requested. An account's waiting fees are those of its rows of
    /// the queue that no change canceled, and stay within its cap.
    #[test]
    fn test_blocks_are_undone_exactly_and_keep_the_supply_and_the_policies_in_force(
        blocks in proptest::collection::vec(arbitrary_block(), 1..14),
        has_small_budget in any::<bool>(),
    ) {
        let mut world = generated_world(if has_small_budget {
            starknet_pq_ledger_core::MAX_RELEASE_GAS
        } else {
            starknet_pq_ledger_core::BLOCK_GAS_LIMIT
        });
        let (_, senders) = actors();
        let mut seeds = NEW_ADDRESS_SEEDS;
        let mut now = START;
        let mut applied_blocks = Vec::new();
        for (seconds_after_parent, actions) in &blocks {
            let parent_time = now;
            now += seconds_after_parent;
            let txs = valid_txs(&world, now, actions, &mut seeds);
            let rows_before = world.storage.state_rows();
            let supply_before = world.total_supply();
            let configs_before: Vec<_> = senders
                .iter()
                .map(|sender| (world.policy_state(sender.address), world.in_force(sender.address, parent_time)))
                .collect();
            let applied = world.apply(now, &txs).unwrap();
            prop_assert_eq!(applied.gas.len(), txs.len());

            prop_assert_eq!(world.total_supply(), supply_before + REWARD);
            for (sender, (row_before, in_force_before)) in senders.iter().zip(configs_before) {
                // No request of this account in the block, and no change pending before it:
                // what was in force is in force.
                if world.policy_state(sender.address) == row_before
                    && in_force_before.1.is_none()
                {
                    prop_assert_eq!(world.in_force(sender.address, now), in_force_before);
                }
                let waiting_fees = world.record(sender.address).waiting_fees;
                prop_assert_eq!(waiting_fees, world.fees_of_live_rows(sender.address));
                prop_assert!(waiting_fees <= sender.policy.delayed_fee_cap());
            }
            applied_blocks.push((applied, rows_before));
        }
        for (applied, rows_before) in applied_blocks.into_iter().rev() {
            world.revert(&applied);
            prop_assert_eq!(world.storage.state_rows(), rows_before);
        }
    }

}
