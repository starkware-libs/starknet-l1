use std::collections::HashMap;

use proptest::prelude::*;
use starknet_pq_ledger_core::{
    Amount, CancelCount, Delay, DelayedTransfer, DelayedTransferKey, Digest, GasAmount,
    MAX_RELEASE_GAS, MAX_TXS_PER_BLOCK, WatcherState,
};

use crate::executor::StateFailure;
use crate::hash::{Address, BlockHash, TxHash};
use crate::release_outcome::{ReleaseEffect, ReleaseListEntry, outcomes_of, release_commitment};
use crate::storage::{AccountRecord, StateRow, StateStorage, Storage};
use crate::test_world::{
    DAY, FUNDS, HOUR, PRODUCER, REWARD, START, TestAccount, Tx, World, alert, fee, fresh, guarded,
    keeping_change, params_with, plain, record, tower, transfer, transfers, trivial_change,
};
use crate::transaction::test_support::configured;
use crate::transfer_status::TransferStatusEntry;
use crate::tx_execution::{BrokenInvariant, DelayedQueueError};
use crate::tx_list_entry::TxListEntry;

/// A chain on which these have sent their first action: the guardian, an account it guards
/// that names tower 1, and tower 1. Returns the guardian and the guarded account.
fn guarded_world() -> (World, TestAccount, TestAccount) {
    let guardian = plain(9);
    let alice = guarded(1, &guardian, vec![tower(1).address]);
    let mut world = World::new();
    for configured in [&guardian, &alice, &tower(1)] {
        world.seed_configured(configured);
    }
    (world, guardian, alice)
}

/// The time a transfer of the guarded account requested at [`START`] is due, with no alert.
const DUE_TIME: u64 = START + 2 * HOUR;

/// What the status index holds for the transfer `tx` requested, by block.
fn status(world: &World, tx: &Tx) -> HashMap<BlockHash, TransferStatusEntry> {
    world
        .storage
        .transfer_status(tx.tx_hash())
        .into_iter()
        .collect()
}

fn release(tx: &Tx, effect: ReleaseEffect) -> ReleaseListEntry {
    ReleaseListEntry {
        tx_hash: tx.tx_hash(),
        effect,
    }
}

#[test]
fn test_a_row_is_released_by_the_first_block_stamped_at_its_release_time() {
    let (mut world, guardian, alice) = guarded_world();
    let recipient = fresh(0x51);
    let tx = transfer(&alice, 1, &[(recipient, 700)]).by_both(&guardian);
    let requested = world.apply(START, core::slice::from_ref(&tx)).unwrap();
    let balance_after_request = FUNDS - fee(requested.gas[0]);
    // The status index holds the request, with its sender, its count and its time.
    let request_entry = (
        requested.header.hash(),
        TransferStatusEntry::Requested {
            release_time: DUE_TIME,
        },
    );
    assert_eq!(status(&world, &tx), HashMap::from([request_entry]));

    // A second before its release time the row is not examined: the header commits to no
    // outcome.
    let early = world.apply(DUE_TIME - 1, &[]).unwrap();
    assert_eq!(early.releases, vec![]);
    assert_eq!(early.header.release_commitment, release_commitment(&[]));
    assert_eq!(world.queue().len(), 1);
    assert_eq!(world.record(recipient), AccountRecord::default());

    // At its release time it is paid: the sender debited, the recipient's record created.
    let rows_before = world.storage.state_rows();
    let supply_before = world.total_supply();
    let released = release(&tx, ReleaseEffect::Released);
    let at_due_time = world.header_of(DUE_TIME, &[]);
    assert_eq!(at_due_time.releases, vec![released]);
    // A header that commits to no outcome is refused, and writes nothing.
    let mut no_outcome = at_due_time.header;
    no_outcome.release_commitment = release_commitment(&[]);
    assert_eq!(
        world.apply_under(&no_outcome, &[]),
        Err(StateFailure::ReleaseCommitmentMismatch {
            expected: release_commitment(&outcomes_of(&[released]))
        })
    );
    assert_eq!(world.storage.state_rows(), rows_before);
    world.apply_under(&at_due_time.header, &[]).unwrap();
    assert_eq!(
        status(&world, &tx),
        HashMap::from([
            request_entry,
            (
                at_due_time.header.hash(),
                TransferStatusEntry::Examined(ReleaseEffect::Released)
            ),
        ])
    );
    assert_eq!(world.balance(alice.address), balance_after_request - 700);
    assert_eq!(world.record(recipient), record(700, 0));
    assert_eq!(world.queue(), vec![]);
    // Releases add no fee or inclusion gas. Only the reward increases supply.
    assert_eq!(at_due_time.header.gas_used, GasAmount(0));
    assert_eq!(world.total_supply(), supply_before + REWARD);
    assert_eq!(world.balance(PRODUCER), 3 * REWARD + fee(requested.gas[0]));
    // The reads that a producer makes of the phase agree with the block.
    world.revert(&at_due_time);
    assert_eq!(world.storage.state_rows(), rows_before);
    assert_eq!(status(&world, &tx), HashMap::from([request_entry]));
    assert_eq!(
        world
            .executor
            .releases(&world.storage, &world.params, DUE_TIME),
        Ok(vec![released])
    );
    let fields = world
        .executor
        .build_block(
            &world.storage,
            &world.params,
            GasAmount(u64::MAX),
            MAX_TXS_PER_BLOCK,
            DUE_TIME,
            [],
        )
        .unwrap();
    assert_eq!(
        (fields.gas_used, fields.release_commitment),
        (GasAmount(0), release_commitment(&outcomes_of(&[released])))
    );
}

#[test]
fn test_a_transfer_is_dropped_as_canceled_whatever_became_of_the_change_that_canceled_it() {
    // The change that cancels is still pending when the row is read, is due by then, or was
    // itself replaced.
    for case in ["pending", "due", "replaced"] {
        let (mut world, guardian, alice) = guarded_world();
        let recipient = fresh(0x51);
        let tx = transfer(&alice, 1, &[(recipient, 700)]).by_both(&guardian);
        world.apply(START, core::slice::from_ref(&tx)).unwrap();
        let read_at = match case {
            // The owner's trivial change waits a day.
            "pending" => {
                world
                    .apply(START + 1, &[trivial_change(&alice, 2)])
                    .unwrap();
                DUE_TIME
            }
            // A change of both is due two hours after its request.
            "due" => {
                world
                    .apply(START + 1, &[trivial_change(&alice, 2).by_both(&guardian)])
                    .unwrap();
                DUE_TIME + HOUR
            }
            _ => {
                world
                    .apply(START + 1, &[trivial_change(&alice, 2)])
                    .unwrap();
                world
                    .apply(START + 2, &[trivial_change(&alice, 3).by_both(&guardian)])
                    .unwrap();
                DUE_TIME
            }
        };
        let balance_before = world.balance(alice.address);
        let applied = world.apply(read_at, &[]).unwrap();
        assert_eq!(
            applied.releases,
            vec![release(&tx, ReleaseEffect::DroppedCanceled)],
            "{case}"
        );
        assert_eq!(
            status(&world, &tx).get(&applied.header.hash()),
            Some(&TransferStatusEntry::Examined(
                ReleaseEffect::DroppedCanceled
            )),
            "{case}"
        );
        assert_eq!(world.queue(), vec![], "{case}");
        assert_eq!(world.balance(alice.address), balance_before, "{case}");
        // The cancel had freed the fee, so the drop frees nothing.
        assert_eq!(
            world.record(alice.address).waiting_fees,
            Amount(0),
            "{case}"
        );
        assert_eq!(world.record(recipient), AccountRecord::default(), "{case}");
    }
}

#[test]
fn test_a_transfer_a_pending_change_kept_obeys_the_watcher_of_the_policy_still_in_force() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(START, core::slice::from_ref(&tx)).unwrap();
    // A change of both to a policy with no watcher, which keeps the transfer. The watcher's
    // alert of a day holds the change, and it holds the transfer the change kept: the
    // proposal that names no watcher is not in force when the transfer is read.
    let watcherless = guarded(1, &guardian, vec![]).policy;
    world
        .apply(
            START + 1,
            &[keeping_change(&alice, 2, watcherless.clone()).by_both(&guardian)],
        )
        .unwrap();
    world
        .apply(START + 2, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    assert_eq!(
        world.in_force(alice.address, DUE_TIME),
        (alice.policy.clone(), Some(START + 1 + DAY))
    );
    assert_eq!(
        world.apply(DUE_TIME, &[]).unwrap().releases,
        vec![release(
            &tx,
            ReleaseEffect::Rescheduled {
                release_time: START + DAY
            }
        )]
    );
    assert_eq!(
        world.apply(START + DAY, &[]).unwrap().releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    assert_eq!(world.balance(fresh(0x51)), 700);
    assert_eq!(world.record(alice.address).waiting_fees, Amount(0));
}

#[test]
fn test_a_kept_transfer_read_once_the_change_is_in_force_obeys_the_new_policy() {
    let (mut world, guardian, alice) = guarded_world();
    // A change of both to a policy with no watcher, due in two hours. A transfer requested
    // while it waits is taken under the policy in force, for two hours of its own.
    let watcherless = guarded(1, &guardian, vec![]).policy;
    world
        .apply(
            START,
            &[keeping_change(&alice, 1, watcherless.clone()).by_both(&guardian)],
        )
        .unwrap();
    let tx = transfer(&alice, 2, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(START + 1, core::slice::from_ref(&tx)).unwrap();
    // The alert of the watcher that the policy in force no longer names does not hold it.
    world
        .apply(DUE_TIME, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    assert_eq!(
        world.in_force(alice.address, DUE_TIME + 1),
        (watcherless, None)
    );
    assert_eq!(
        world.apply(DUE_TIME + 1, &[]).unwrap().releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    assert_eq!(world.balance(fresh(0x51)), 700);
}

#[test]
fn test_a_transfer_requested_after_a_change_is_not_canceled_by_it() {
    let (mut world, guardian, alice) = guarded_world();
    world
        .apply(START, &[trivial_change(&alice, 1).by_both(&guardian)])
        .unwrap();
    // Requested once the change is due: the row carries the count the change left, and so
    // does the request in the status index.
    let tx = transfer(&alice, 2, &[(fresh(0x51), 700)]).by_both(&guardian);
    let requested = world.apply(DUE_TIME, core::slice::from_ref(&tx)).unwrap();
    assert_eq!(
        status(&world, &tx),
        HashMap::from([(
            requested.header.hash(),
            TransferStatusEntry::Requested {
                release_time: DUE_TIME + 2 * HOUR,
            }
        )])
    );
    let applied = world.apply(DUE_TIME + 2 * HOUR, &[]).unwrap();
    assert_eq!(
        applied.releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    assert_eq!(world.balance(fresh(0x51)), 700);
}

#[test]
fn test_a_row_whose_sender_cannot_pay_its_amounts_is_dropped_and_pays_nothing() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 300), (fresh(0x52), 400)]).by_both(&guardian);
    let requested = world.apply(START, core::slice::from_ref(&tx)).unwrap();
    let paid_fee = Amount(fee(requested.gas[0]));
    assert_eq!(world.record(alice.address).waiting_fees, paid_fee);
    // A unit short of the two amounts: nothing is paid, not the first of them.
    world.set_balance(alice.address, 699);
    let dropped = world.apply(DUE_TIME, &[]).unwrap();
    let dropped_for_funds = release(&tx, ReleaseEffect::DroppedInsufficientFunds);
    assert_eq!(dropped.releases, vec![dropped_for_funds]);
    assert_eq!(
        dropped.header.release_commitment,
        release_commitment(&outcomes_of(&[dropped_for_funds]))
    );
    assert_eq!(world.balance(alice.address), 699);
    assert_eq!(world.record(alice.address).waiting_fees, Amount(0));
    assert_eq!(world.record(fresh(0x51)), AccountRecord::default());
    assert_eq!(world.record(fresh(0x52)), AccountRecord::default());
    assert_eq!(world.queue(), vec![]);

    // With exactly the amounts the row is released, and leaves nothing.
    world.revert(&dropped);
    assert_eq!(world.record(alice.address).waiting_fees, paid_fee);
    world.set_balance(alice.address, 700);
    let released = world.apply(DUE_TIME, &[]).unwrap();
    assert_eq!(
        released.releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    assert_eq!(world.balance(alice.address), 0);
    assert_eq!(world.record(alice.address).waiting_fees, Amount(0));
    assert_eq!(world.balance(fresh(0x51)), 300);
    assert_eq!(world.balance(fresh(0x52)), 400);
}

#[test]
fn test_an_alert_raised_after_the_request_reschedules_the_row_once_per_step() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    let requested = world.apply(START, core::slice::from_ref(&tx)).unwrap();
    let paid_fee = Amount(fee(requested.gas[0]));
    world
        .apply(START + HOUR, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    // Read as ready under the low step, a day: its release point is a day after its own
    // request, which the block has not reached.
    let low_release = START + DAY;
    let rescheduled = world.apply(DUE_TIME, &[]).unwrap();
    assert_eq!(
        rescheduled.releases,
        vec![release(
            &tx,
            ReleaseEffect::Rescheduled {
                release_time: low_release
            }
        )]
    );
    // The row is written under its release point, with the next sequence number.
    let queue = world.queue();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue[0].0,
        DelayedTransferKey {
            release_time: low_release,
            sequence_number: 1
        }
    );
    assert_eq!(queue[0].1.requested_at(), START);
    assert_eq!(queue[0].1.fee(), paid_fee);
    assert_eq!(world.record(alice.address).waiting_fees, paid_fee);
    assert_eq!(world.record(fresh(0x51)), AccountRecord::default());
    // Not examined before that time.
    assert_eq!(world.apply(low_release - 1, &[]).unwrap().releases, vec![]);

    // The alert rises to the medium step, two days: the row is rescheduled once more.
    world
        .apply(low_release - 1, &[alert(&tower(1), 2, Delay::TwoDays)])
        .unwrap();
    let medium_release = START + 2 * DAY;
    assert_eq!(
        world.apply(low_release, &[]).unwrap().releases,
        vec![release(
            &tx,
            ReleaseEffect::Rescheduled {
                release_time: medium_release
            }
        )]
    );
    // The alert is still active at the new release point, which the row has now waited: it
    // is released, and not rescheduled twice under one step.
    assert!(medium_release < START + HOUR + 2 * DAY);
    assert_eq!(
        world.apply(medium_release, &[]).unwrap().releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    assert_eq!(world.record(alice.address).waiting_fees, Amount(0));
    assert_eq!(world.balance(fresh(0x51)), 700);
}

#[test]
fn test_a_row_that_has_waited_the_active_step_is_released() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(START, core::slice::from_ref(&tx)).unwrap();
    world
        .apply(START + HOUR, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    // No block reads the row until a day after its request: the low alert is still active,
    // and the row has waited its step.
    let applied = world.apply(START + DAY, &[]).unwrap();
    assert_eq!(
        applied.releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
    // A second earlier it would have been rescheduled to that time.
    world.revert(&applied);
    assert_eq!(
        world.apply(START + DAY - 1, &[]).unwrap().releases,
        vec![release(
            &tx,
            ReleaseEffect::Rescheduled {
                release_time: START + DAY
            }
        )]
    );
}

#[test]
fn test_initial_release_and_reschedule_preserve_the_exact_request_second() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(START + 7, core::slice::from_ref(&tx)).unwrap();
    let release_time = START + 7 + 2 * HOUR;
    assert_eq!(world.queue()[0].0.release_time, release_time);
    world
        .apply(START + HOUR, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    // Under the low step it is due a day after its request.
    let rescheduled_to = START + 7 + DAY;
    assert_eq!(
        world.apply(release_time, &[]).unwrap().releases,
        vec![release(
            &tx,
            ReleaseEffect::Rescheduled {
                release_time: rescheduled_to
            }
        )]
    );
    // A second before that point it is not examined, and at it it is released.
    assert_eq!(
        world.apply(rescheduled_to - 1, &[]).unwrap().releases,
        vec![]
    );
    assert_eq!(
        world.apply(rescheduled_to, &[]).unwrap().releases,
        vec![release(&tx, ReleaseEffect::Released)]
    );
}

#[test]
fn test_alert_remains_in_force_after_its_duration_until_explicitly_cleared() {
    let (mut world, guardian, alice) = guarded_world();
    let watcher = tower(1);
    world
        .apply(START, &[alert(&watcher, 1, Delay::OneDay)])
        .unwrap();
    let raised = world.storage.watcher(watcher.address);
    let requested = START + DAY + 1;
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(requested, &[tx]).unwrap();
    assert_eq!(world.queue()[0].0.release_time, requested + DAY);
    let clear = world
        .apply(requested + 1, &[alert(&watcher, 2, Delay::Zero)])
        .unwrap();
    assert_eq!(world.storage.watcher(watcher.address).current(), None);
    assert_eq!(world.queue()[0].0.release_time, requested + DAY);
    world.revert(&clear);
    assert_eq!(world.storage.watcher(watcher.address), raised);
}

#[test]
fn test_a_second_changes_the_release_commitment_at_the_deadline() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(fresh(0x51), 700)]).by_both(&guardian);
    world.apply(START, core::slice::from_ref(&tx)).unwrap();
    // A low alert raised an hour later: the row is due a day after its request.
    world
        .apply(START + HOUR, &[alert(&tower(1), 1, Delay::OneDay)])
        .unwrap();
    world.apply(DUE_TIME, &[]).unwrap();
    let release_time = START + DAY;
    let in_block = [transfer(&guardian, 1, &[(fresh(0x52), 5)])];
    let first = world.header_of(release_time, &in_block);
    assert_eq!(first.releases, vec![release(&tx, ReleaseEffect::Released)]);
    let early = world.header_of(release_time - 1, &in_block);
    assert!(early.releases.is_empty());
    assert_ne!(
        early.header.release_commitment,
        first.header.release_commitment
    );
}

#[test]
fn test_the_phase_stops_at_the_first_row_that_does_not_fit_its_budget() {
    // The heaviest release consumes the entire 106,000 gas limit: sixteen recipients, and
    // the six watchers of each of two policies, the one a change left less than two weeks
    // ago, whose histories decide when the change is in force, and the one it brought.
    let guardian = plain(9);
    let sorted_towers = |numbers: core::ops::RangeInclusive<u8>| {
        let mut watchers: Vec<_> = numbers.map(|number| tower(number).address).collect();
        watchers.sort_unstable();
        watchers
    };
    let alice = guarded(1, &guardian, sorted_towers(1..=6));
    let mut world = World::on(params_with(MAX_RELEASE_GAS));
    world.seed_configured(&guardian);
    world.seed_configured(&alice);
    // A change of both that keeps transfers, to a policy of six other watchers, due in two
    // hours.
    let other_watchers = guarded(1, &guardian, sorted_towers(7..=12)).policy;
    world
        .apply(
            START - 1,
            &[keeping_change(&alice, 1, other_watchers).by_both(&guardian)],
        )
        .unwrap();
    // A light row, the heaviest row, and a light row behind it, due at the same time, when
    // the change is in force.
    let sixteen_new: Vec<(Address, u128)> = (0..16).map(|index| (fresh(0x60 + index), 1)).collect();
    let light_first = transfer(&alice, 2, &[(guardian.address, 5)]).by_both(&guardian);
    let heaviest = transfer(&alice, 3, &sixteen_new).by_both(&guardian);
    let light_behind = transfer(&alice, 4, &[(guardian.address, 7)]).by_both(&guardian);
    world
        .apply(
            START,
            &[light_first.clone(), heaviest.clone(), light_behind.clone()],
        )
        .unwrap();
    // The first fits. The heaviest does not fit what is left, and the phase does not look
    // past it for the light row behind, which would fit.
    assert_eq!(
        world.apply(DUE_TIME, &[]).unwrap().releases,
        vec![release(&light_first, ReleaseEffect::Released)]
    );
    assert_eq!(world.queue().len(), 2);
    // What was ready and not reached is first in the next block: the heaviest takes the
    // whole budget, and the light row waits one block more.
    assert_eq!(
        world.apply(DUE_TIME + 1, &[]).unwrap().releases,
        vec![release(&heaviest, ReleaseEffect::Released)]
    );
    assert_eq!(
        world.apply(DUE_TIME + 2, &[]).unwrap().releases,
        vec![release(&light_behind, ReleaseEffect::Released)]
    );
    assert_eq!(world.queue(), vec![]);
    assert_eq!(world.balance(fresh(0x6f)), 1);
}

#[test]
fn test_an_alert_after_the_deadline_reaches_only_payments_left_in_the_queue() {
    let guardian = plain(9);
    let watcher = tower(1);
    let alice = guarded(1, &guardian, vec![watcher.address]);
    let mut world = World::on(params_with(MAX_RELEASE_GAS));
    for account in [&guardian, &watcher, &alice] {
        world.seed_configured(account);
    }
    let recipients: Vec<_> = (0..16).map(|index| (fresh(0x60 + index), 1)).collect();
    let first = transfer(&alice, 1, &recipients).by_both(&guardian);
    let second = transfer(&alice, 2, &recipients[..11]).by_both(&guardian);
    world
        .apply(START, &[first.clone(), second.clone()])
        .unwrap();

    // Both are overdue. The first uses 62,000, leaving 44,000 for a row needing 47,000.
    let block = world
        .apply(DUE_TIME + 1, &[alert(&watcher, 1, Delay::OneDay)])
        .unwrap();
    assert_eq!(
        block.releases,
        vec![release(&first, ReleaseEffect::Released)]
    );
    let later = world.apply(DUE_TIME + 2, &[]).unwrap();
    assert_eq!(
        later.releases,
        vec![release(
            &second,
            ReleaseEffect::Rescheduled {
                release_time: START + DAY
            }
        )]
    );
}

#[test]
fn test_a_reschedule_leaves_the_recipient_allowance_for_the_next_row() {
    let guardian = plain(9);
    let watcher = tower(1);
    let alice = guarded(1, &guardian, vec![watcher.address]);
    let recipients: Vec<_> = (0..16).map(|index| (fresh(0x60 + index), 1)).collect();
    let requests =
        [1, 2, 3, 4, 5].map(|nonce| transfer(&alice, nonce, &recipients).by_both(&guardian));
    // Four rows can be examined for 14,000 each. The fifth still needs a full
    // 62,000 available, even though the same watcher will postpone it.
    for (budget, count) in [(117_999, 4), (118_000, 5)] {
        let mut world = World::on(params_with(GasAmount(budget)));
        for account in [&guardian, &watcher, &alice] {
            world.seed_configured(account);
        }
        for &(id, _) in &recipients {
            world.fund(id);
        }
        world.apply(START, &requests).unwrap();
        world
            .apply(START + HOUR, &[alert(&watcher, 1, Delay::OneDay)])
            .unwrap();
        let before = world.storage.state_rows();
        let applied = world.apply(DUE_TIME, &[]).unwrap();
        let expected: Vec<_> = requests[..count]
            .iter()
            .map(|tx| {
                release(
                    tx,
                    ReleaseEffect::Rescheduled {
                        release_time: START + DAY,
                    },
                )
            })
            .collect();
        assert_eq!(applied.releases, expected);
        assert_eq!(world.queue().len(), 5);
        world.revert(&applied);
        assert_eq!(world.storage.state_rows(), before);
    }
}

#[test]
fn test_a_postponed_payment_joins_the_end_of_its_new_deadline() {
    let (mut world, guardian, alice) = guarded_world();
    let first = transfer(&alice, 1, &[(guardian.address, 5)]).by_both(&guardian);
    let second = transfer(&alice, 2, &[(guardian.address, 7)]).by_both(&guardian);
    world
        .apply(
            START,
            &[
                first.clone(),
                alert(&tower(1), 1, Delay::OneDay),
                second.clone(),
            ],
        )
        .unwrap();
    world.apply(DUE_TIME, &[]).unwrap();
    assert_eq!(
        world.apply(START + DAY, &[]).unwrap().releases,
        vec![
            release(&second, ReleaseEffect::Released),
            release(&first, ReleaseEffect::Released),
        ]
    );
}

#[test]
fn test_a_queue_row_whose_sender_has_no_config_row_fails_the_block() {
    let mut world = World::new();
    let tx_hash = TxHash(Digest([0x77; 32]));
    world.seed(vec![
        StateRow::Account(fresh(0x71), record(FUNDS, 1)),
        StateRow::DelayedTransfer(
            DelayedTransferKey {
                release_time: START,
                sequence_number: 0,
            },
            Some(
                DelayedTransfer::new(
                    tx_hash,
                    fresh(0x71),
                    START - 2 * HOUR,
                    CancelCount(0),
                    Amount(0),
                    0,
                    transfers(&[(fresh(0x51), 5)]),
                )
                .unwrap(),
            ),
        ),
        StateRow::DelayedSequence(1),
    ]);
    let rows_before = world.storage.state_rows();
    let failure = StateFailure::Release {
        failure: BrokenInvariant::DelayedTransferSenderHasNoPolicy { tx_hash }.into(),
    };
    assert_eq!(world.apply(START, &[]), Err(failure));
    assert_eq!(world.storage.state_rows(), rows_before);
    assert_eq!(
        world
            .executor
            .releases(&world.storage, &world.params, START),
        Err(failure)
    );
    assert_eq!(
        world.executor.build_block(
            &world.storage,
            &world.params,
            GasAmount(u64::MAX),
            MAX_TXS_PER_BLOCK,
            START,
            []
        ),
        Err(failure)
    );
    // The row is not ready a second earlier, and the block is valid.
    assert_eq!(world.apply(START - 1, &[]).unwrap().releases, vec![]);
}

#[test]
fn test_a_queue_row_whose_cancel_count_is_above_its_senders_fails_the_block() {
    let (mut world, guardian, alice) = guarded_world();
    let tx_hash = TxHash(Digest([0x77; 32]));
    // The record of the sender holds count 0.
    world.seed(vec![
        StateRow::DelayedTransfer(
            DelayedTransferKey {
                release_time: START,
                sequence_number: 0,
            },
            Some(
                DelayedTransfer::new(
                    tx_hash,
                    alice.address,
                    START - 2 * HOUR,
                    CancelCount(1),
                    Amount(0),
                    0,
                    transfers(&[(guardian.address, 5)]),
                )
                .unwrap(),
            ),
        ),
        StateRow::DelayedSequence(1),
    ]);
    let rows_before = world.storage.state_rows();
    assert_eq!(
        world.apply(START, &[]),
        Err(StateFailure::Release {
            failure: BrokenInvariant::CancelCountAboveSender { tx_hash }.into(),
        })
    );
    assert_eq!(world.storage.state_rows(), rows_before);
}

#[test]
fn test_a_queue_row_whose_fee_is_above_its_senders_waiting_fees_fails_the_block() {
    let (mut world, guardian, alice) = guarded_world();
    let tx = transfer(&alice, 1, &[(guardian.address, 5)]).by_both(&guardian);
    world.apply(START, core::slice::from_ref(&tx)).unwrap();
    let mut short = world.record(alice.address);
    short.waiting_fees = Amount(short.waiting_fees.0 - 1);
    world.seed(vec![StateRow::Account(alice.address, short)]);
    let rows_before = world.storage.state_rows();
    assert_eq!(
        world.apply(DUE_TIME, &[]),
        Err(StateFailure::Release {
            failure: BrokenInvariant::WaitingFeesBelowTransferFee {
                tx_hash: tx.tx_hash()
            }
            .into(),
        })
    );
    assert_eq!(world.storage.state_rows(), rows_before);
}

#[test]
fn test_a_transfer_whose_queue_key_is_in_use_builds_no_block() {
    let (mut world, guardian, alice) = guarded_world();
    let [first, second] =
        [1, 2].map(|nonce| transfer(&alice, nonce, &[(guardian.address, 5)]).by_both(&guardian));
    world.apply(START, core::slice::from_ref(&first)).unwrap();
    // A state seeded to break a rule of the queue: the next row takes the number of the first.
    world.seed(vec![StateRow::DelayedSequence(0)]);
    let entry = TxListEntry {
        tx_hash: second.tx_hash(),
        keys: second.signers.clone(),
    };
    let key_in_use = DelayedTransferKey {
        release_time: DUE_TIME,
        sequence_number: 0,
    };
    assert_eq!(
        world.executor.build_block(
            &world.storage,
            &world.params,
            GasAmount(u64::MAX),
            MAX_TXS_PER_BLOCK,
            START,
            [(&second.body, entry)]
        ),
        Err(StateFailure::Tx {
            index: 0,
            failure: BrokenInvariant::DelayedQueue(DelayedQueueError::KeyInUse(key_in_use)).into(),
        })
    );
}

/// A row of the queue as a generated state seeds it.
#[derive(Clone, Debug)]
struct SeededRow {
    /// Which of the three seeded accounts sent it.
    sender_index: usize,
    /// Its release time, in seconds after [`START`].
    release_offset: u64,
    cancel_count: CancelCount,
    fee: Amount,
    amounts: Vec<u128>,
    /// How many of its recipients have no record, which its request paid for.
    num_new_recipients: usize,
}

fn arbitrary_seeded_row() -> impl Strategy<Value = SeededRow> {
    (
        0usize..3,
        0u64..6,
        0u32..2,
        1u128..100,
        proptest::collection::vec(1u128..600, 0..=16),
        any::<proptest::sample::Index>(),
    )
        .prop_map(
            |(sender_index, release_offset, cancel_count, fee, amounts, num_new_recipients)| {
                SeededRow {
                    sender_index,
                    release_offset,
                    cancel_count: CancelCount(cancel_count),
                    fee: Amount(fee),
                    num_new_recipients: num_new_recipients.index(amounts.len() + 1),
                    amounts,
                }
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// On any queue and at any timestamp, the phase examines the rows in key order from the
    /// head, none whose release time is above the timestamp, within its budget, and stops
    /// only where the next row is not ready or does not fit. It releases no row whose count
    /// is stale and none before its release point under the active alert, creates and
    /// destroys no coin, leaves each sender the fees of its rows that still wait, and is undone
    /// exactly.
    #[test]
    fn test_the_release_phase_keeps_its_budget_and_releases_only_what_is_due_and_alive(
        seeded_rows in proptest::collection::vec(arbitrary_seeded_row(), 0..24),
        balances in proptest::collection::vec(prop_oneof![Just(0u128), Just(500), Just(FUNDS)], 3),
        alert_level in proptest::sample::select(vec![Delay::Zero,Delay::OneDay,Delay::TwoDays,Delay::OneWeek]),
        alert_offset in 0u64..4,
        now_offset in 0u64..7,
        has_small_budget in any::<bool>(),
    ) {
        let block_release_gas_limit = if has_small_budget {
            MAX_RELEASE_GAS
        } else {
            GasAmount(3 * MAX_RELEASE_GAS.0)
        };
        let mut world = World::on(params_with(block_release_gas_limit));
        let guardian = plain(9);
        let senders: Vec<TestAccount> = (1..=3)
            .map(|seed| guarded(seed, &guardian, vec![tower(1).address]))
            .collect();
        let requested_at = START - 2 * HOUR - 7;
        let mut watcher=WatcherState::default();
        if alert_level!=Delay::Zero {watcher.transition(alert_level,requested_at+alert_offset).unwrap();}
        let mut rows=vec![StateRow::Watcher(tower(1).address,watcher)];
        for (index, sender) in senders.iter().enumerate() {
            let waiting_fees = seeded_rows
                .iter()
                .filter(|row| row.sender_index == index && row.cancel_count == CancelCount(1))
                .map(|row| row.fee.0)
                .sum();
            rows.push(StateRow::Account(sender.address, AccountRecord {
                waiting_fees: Amount(waiting_fees),
                cancel_count: CancelCount(1),
                ..record(balances[index], 1)
            }));
            rows.push(StateRow::AccountPolicyState(
                sender.address,
                Some(configured(sender.policy.clone())),
            ));
        }
        for (sequence_number, seeded_row) in seeded_rows.iter().enumerate() {
            let sequence_number = u64::try_from(sequence_number).unwrap();
            let list: Vec<(Address, u128)> = seeded_row
                .amounts
                .iter()
                .enumerate()
                .map(|(index, amount)| {
                    // The first recipients are new addresses, the others the guardian.
                    let recipient = if index < seeded_row.num_new_recipients {
                        fresh(0x40 + u8::try_from(index).unwrap())
                    } else {
                        guardian.address
                    };
                    (recipient, *amount)
                })
                .collect();
            let mut tx_hash = [0u8; 32];
            tx_hash[..8].copy_from_slice(&sequence_number.to_le_bytes());
            rows.push(StateRow::DelayedTransfer(
                DelayedTransferKey {
                    release_time: START + seeded_row.release_offset,
                    sequence_number,
                },
                Some(
                    DelayedTransfer::new(
                        TxHash(Digest(tx_hash)),
                        senders[seeded_row.sender_index].address,
                        requested_at,
                        seeded_row.cancel_count,
                        seeded_row.fee,
                        u8::try_from(seeded_row.num_new_recipients).unwrap(),
                        transfers(&list),
                    )
                    .unwrap(),
                ),
            ));
        }
        if !seeded_rows.is_empty() {
            rows.push(StateRow::DelayedSequence(u64::try_from(seeded_rows.len()).unwrap()));
        }
        world.seed(rows);

        let now = START + now_offset;
        // The tower's alert is raised about two hours before `now` and its step is at least a
        // day, so it is active at `now` whenever its level names a step. Every sender names
        // the tower, and waits the longer of its two hours and that step.
        let active_step_seconds=alert_level.seconds();
        let wait_seconds = active_step_seconds.max(2 * HOUR);
        let release_point = requested_at + wait_seconds;
        let queue_before = world.queue();
        let rows_before = world.storage.state_rows();
        let supply_before = world.total_supply();
        let applied = world.apply(now, &[]).unwrap();

        // The rows examined are the head of the queue, in order.
        let num_examined = applied.releases.len();
        prop_assert!(num_examined <= queue_before.len());
        // Every sender has one watcher. Cancellation skips its read, even if an alert is active.
        let examination = |row: &DelayedTransfer| {
            if row.cancel_count() == CancelCount(1) {
                14_000
            } else {
                10_000
            }
        };
        let terminal = |row: &DelayedTransfer| GasAmount(
            examination(row) + 3_000 * u64::try_from(row.transfers().len()).unwrap()
        );
        let mut budget_left = block_release_gas_limit;
        for (release, (key, delayed_transfer)) in applied.releases.iter().zip(&queue_before) {
            prop_assert_eq!(release.tx_hash, delayed_transfer.tx_hash());
            prop_assert!(key.release_time <= now);
            prop_assert!(terminal(delayed_transfer) <= budget_left);
            let charge = if matches!(release.effect, ReleaseEffect::Rescheduled { .. }) {
                GasAmount(examination(delayed_transfer))
            } else {
                terminal(delayed_transfer)
            };
            budget_left = budget_left.checked_sub(charge).unwrap();
            let is_stale = delayed_transfer.cancel_count() != CancelCount(1);
            prop_assert_eq!(release.effect == ReleaseEffect::DroppedCanceled, is_stale);
            // A row that is alive is rescheduled to its release point when that is above
            // the timestamp, and paid or dropped for funds only when it is not.
            match release.effect {
                ReleaseEffect::DroppedCanceled => {}
                ReleaseEffect::Rescheduled { release_time } => {
                    prop_assert_eq!(release_time, release_point);
                    prop_assert!(release_point > now);
                }
                ReleaseEffect::Released | ReleaseEffect::DroppedInsufficientFunds => {
                    prop_assert!(release_point <= now);
                }
            }
        }
        // It stopped at a row that is not ready or does not fit, or at the end of the queue.
        if let Some((key, delayed_transfer)) = queue_before.get(num_examined) {
            prop_assert!(
                key.release_time > now || terminal(delayed_transfer) > budget_left
            );
        }
        for sender in &senders {
            prop_assert_eq!(
                world.record(sender.address).waiting_fees,
                world.fees_of_live_rows(sender.address)
            );
        }
        // The block has no transaction: it mints its reward, and the releases only move.
        prop_assert_eq!(world.total_supply(), supply_before + REWARD);
        prop_assert_eq!(
            applied.header.release_commitment,
            release_commitment(&outcomes_of(&applied.releases))
        );
        world.revert(&applied);
        prop_assert_eq!(world.storage.state_rows(), rows_before);
    }
}
