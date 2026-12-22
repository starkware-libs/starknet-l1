//! Gas and the required balance, with the expected values worked out by hand from the
//! documented costs.

use proptest::prelude::*;

use crate::CancelCount;
use crate::delayed_transfer::DelayedTransfer;
use crate::encoding::{BoundedVec, Encode};
use crate::gas::{
    BALANCE_CHANGE_GAS, BLOCK_GAS_LIMIT, BODY_BYTE_GAS, DELAYED_ROW_GAS, Effect, GasEffect,
    KIND_GAS_MAX, MAX_DELAYED_TRANSFER_WEIGHT, NumRequiredSignatures, POLICY_BYTE_GAS,
    RECORD_CREATE_GAS, SIGNATURE_VERIFICATION_GAS, action_gas, action_least_gas, action_max_cost,
    action_max_gas, delayed_transfer_weight, num_required_signatures,
};
use crate::metadata::{METADATA_BYTES, Metadata};
use crate::transaction::{
    Action, MAX_RECIPIENTS, MAX_TX_BODY_BYTES, TransactionVersion, TxBody, TxHash,
};
use crate::{
    AccountPolicy, Delay, LogicalKey, MAX_SIGNATURES, PublicKey, RoleLists, SignatureScheme,
    Triplet, TripletIndex,
};
use crate::{Address, Amount, Digest, GasAmount, GasPrice, Nonce, Transfer, Transfers};

#[test]
fn test_costs_are_the_documented_placeholders() {
    assert_eq!(SIGNATURE_VERIFICATION_GAS, GasAmount(50_000));
    assert_eq!(BALANCE_CHANGE_GAS, GasAmount(500));
    assert_eq!(BODY_BYTE_GAS, GasAmount(16));
    assert_eq!(RECORD_CREATE_GAS, GasAmount(20_000));
    assert_eq!(POLICY_BYTE_GAS, GasAmount(64));
    assert_eq!(BLOCK_GAS_LIMIT, GasAmount(30_000_000));
}

fn transfer(index: u8, amount: u128) -> Transfer {
    Transfer {
        recipient: Address(Digest([index; 32])),
        amount: Amount(amount),
    }
}

// The gas of the transactions of the account design: the gas table of the P2P design's
// item 30, each case with its value worked out by hand.

fn first() -> TripletIndex {
    TripletIndex::new(0).unwrap()
}
fn key(seed: u8) -> PublicKey {
    PublicKey::new(SignatureScheme::SlhBlake2s128s, &[seed; 32]).unwrap()
}
fn policy(count: u8) -> AccountPolicy {
    let keys = (1..=count)
        .map(|n| LogicalKey::new(key(n), None).unwrap())
        .collect();
    let rows = BoundedVec::new(vec![Triplet::INITIAL]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(keys).unwrap(),
        rows.clone(),
        rows,
        None,
        BoundedVec::new(vec![]).unwrap(),
        Some(1),
        None,
    )
    .unwrap()
}
fn tx_body(action: Action) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: Address(Digest([0x11; 32])),
        nonce: Nonce(7),
        price: GasPrice(5),
        action,
        metadata: None,
    }
}

/// What the state asks of an account whose threshold is one, for a transaction not signed with
/// the custodian.
const ONE_SIGNATURE: NumRequiredSignatures = NumRequiredSignatures(1);

/// `num_transfers` transfers of 1, 2, … to distinct recipients.
fn transfers(num_transfers: usize) -> Transfers {
    Transfers::new(
        (1..=num_transfers)
            .map(|index| {
                let index = u8::try_from(index).unwrap();
                transfer(index, u128::from(index))
            })
            .collect(),
    )
    .expect("within the cap")
}

#[test]
fn test_a_waiting_row_costs_what_a_new_record_costs() {
    assert_eq!(DELAYED_ROW_GAS, GasAmount(20_000));
}

/// A transfer that waits in the queue, of `num_transfers` transfers, whose request paid to
/// create `num_records_paid_for` records.
fn queued_transfer(num_transfers: usize, num_records_paid_for: u8) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash(Digest([7; 32])),
        Address(Digest([0xa1; 32])),
        1_000,
        CancelCount(0),
        num_records_paid_for,
        transfers(num_transfers),
    )
    .expect("no more records than transfers")
}

#[test]
fn test_the_weight_of_a_delayed_transfer_is_its_row_its_credits_and_its_new_records() {
    // One recipient that has a record, and one that has none.
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(1, 0)),
        GasAmount(20_500)
    );
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(1, 1)),
        GasAmount(40_500)
    );
    // Each transfer adds a balance change, and each record paid for a record.
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(3, 0)),
        GasAmount(21_500)
    );
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(3, 2)),
        GasAmount(61_500)
    );
    // A row with no transfer weighs its row.
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(0, 0)),
        GasAmount(20_000)
    );
}

#[test]
fn test_the_heaviest_delayed_transfer_creates_a_record_for_each_of_the_most_recipients() {
    assert_eq!(MAX_DELAYED_TRANSFER_WEIGHT, GasAmount(348_000));
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(MAX_RECIPIENTS, 16)),
        MAX_DELAYED_TRANSFER_WEIGHT
    );
    // One record fewer is lighter by a record.
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(MAX_RECIPIENTS, 15)),
        GasAmount(328_000)
    );
}

#[test]
fn test_every_transaction_pays_for_its_signatures_its_body_and_one_balance_change() {
    // An alert's body is 60 bytes. A raise does nothing more.
    let alert = tx_body(Action::Alert {
        level: Delay::TwoWeeks,
    });
    assert_eq!(alert.encoded_len(), 60);
    assert_eq!(
        action_gas(&alert, ONE_SIGNATURE, GasEffect::NOTHING),
        GasAmount(50_000 + 60 * 16 + 500)
    );
    assert_eq!(
        action_gas(&alert, ONE_SIGNATURE, GasEffect::NOTHING),
        GasAmount(51_460)
    );
}

#[test]
fn test_metadata_costs_the_gas_of_its_bytes_in_the_body_and_nothing_else() {
    // An alert with metadata: the 60 bytes of its body and the 32 of the metadata, at the
    // price of any byte of a body.
    let alert = tx_body(Action::Alert {
        level: Delay::TwoWeeks,
    });
    let alert_with_metadata = TxBody {
        metadata: Some(Metadata([0x5a; METADATA_BYTES])),
        ..alert.clone()
    };
    assert_eq!(alert_with_metadata.encoded_len(), 92);
    assert_eq!(
        action_gas(&alert_with_metadata, ONE_SIGNATURE, GasEffect::NOTHING),
        GasAmount(50_000 + 92 * 16 + 500)
    );
    assert_eq!(
        action_gas(&alert_with_metadata, ONE_SIGNATURE, GasEffect::NOTHING),
        GasAmount(51_972)
    );
    // 512 more than the same alert with none.
    assert_eq!(
        action_gas(&alert, ONE_SIGNATURE, GasEffect::NOTHING).checked_add(GasAmount(32 * 16)),
        Some(GasAmount(51_972))
    );
    // Which bytes they are changes nothing: zeros cost what any others do.
    let alert_with_zeros = TxBody {
        metadata: Some(Metadata([0; METADATA_BYTES])),
        ..alert
    };
    assert_eq!(
        action_gas(&alert_with_zeros, ONE_SIGNATURE, GasEffect::NOTHING),
        GasAmount(51_972)
    );

    // One transfer with metadata, in a body of 109 + 32 bytes: its least gas and its most
    // are those of the transfer with none and the 512 of the metadata.
    let transfer_with_metadata = TxBody {
        metadata: Some(Metadata([0x5a; METADATA_BYTES])),
        ..tx_body(Action::Transfer {
            triplet_index: first(),
            transfers: transfers(1),
        })
    };
    assert_eq!(transfer_with_metadata.encoded_len(), 141);
    assert_eq!(
        action_least_gas(&transfer_with_metadata),
        GasAmount(50_000 + 141 * 16 + 500 + 500)
    );
    assert_eq!(action_least_gas(&transfer_with_metadata), GasAmount(53_256));
    assert_eq!(
        action_max_gas(&transfer_with_metadata, ONE_SIGNATURE),
        GasAmount(50_000 + 141 * 16 + 500 + 20_000 + 500 + 20_000)
    );
    assert_eq!(
        action_max_gas(&transfer_with_metadata, ONE_SIGNATURE),
        GasAmount(93_256)
    );
    // The effect is counted as with none: a transfer that waits is no heavier for the
    // metadata of the transaction that asked for it, which its row does not hold.
    assert_eq!(
        action_gas(
            &transfer_with_metadata,
            ONE_SIGNATURE,
            GasEffect::delays(&queued_transfer(1, 1))
        ),
        GasAmount(52_756 + 40_500)
    );
    assert_eq!(
        delayed_transfer_weight(&queued_transfer(1, 1)),
        GasAmount(40_500)
    );
}

#[test]
fn test_a_transfer_that_pays_now_pays_for_each_credit_and_each_new_record() {
    // One transfer: a body of 59 + 1 + 48 + 1 bytes.
    let body = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: transfers(1),
    });
    assert_eq!(body.encoded_len(), 109);
    let base = 50_000 + 109 * 16 + 500;
    assert_eq!(base, 52_244);
    let Action::Transfer {
        transfers: one_transfer,
        ..
    } = &body.action
    else {
        unreachable!("the body was built with transfers");
    };
    // To a recipient with a record, and to one without.
    assert_eq!(
        action_gas(
            &body,
            ONE_SIGNATURE,
            GasEffect::pays(one_transfer, |_| true)
        ),
        GasAmount(base + 500)
    );
    assert_eq!(
        action_gas(
            &body,
            ONE_SIGNATURE,
            GasEffect::pays(one_transfer, |_| false)
        ),
        GasAmount(base + 500 + 20_000)
    );
    let batch = transfers(3);
    let [first, _, _] = batch.as_slice() else {
        panic!("the test batch contains three transfers");
    };
    let existing = first.recipient;
    assert_eq!(
        GasEffect::pays(&batch, |address| *address == existing),
        GasEffect(Effect::PaysTransfers {
            num_transfers: 3,
            num_created_records: 2
        })
    );
    assert_eq!(GasEffect::pays(&batch, |_| false).gas(), 3 * (500 + 20_000));
    // No transfers: nothing to pay for.
    assert_eq!(
        GasEffect::pays(&transfers(0), |_| false),
        GasEffect(Effect::PaysTransfers {
            num_transfers: 0,
            num_created_records: 0
        })
    );
    assert_eq!(GasEffect::pays(&transfers(0), |_| false).gas(), 0);
}

#[test]
fn test_a_transfer_that_waits_pays_for_its_weight() {
    // One transfer to a recipient that has a record: the row and the credit its release makes.
    let transfer = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: transfers(1),
    });
    let to_a_record = GasEffect::delays(&queued_transfer(1, 0));
    assert_eq!(
        to_a_record,
        GasEffect(Effect::DelaysTransfers {
            num_transfers: 1,
            num_records_paid_for: 0
        })
    );
    assert_eq!(
        action_gas(&transfer, ONE_SIGNATURE, to_a_record),
        GasAmount(52_244 + 20_000 + 500)
    );
    // To a recipient that has none: the record its release creates, paid for now.
    assert_eq!(
        action_gas(
            &transfer,
            ONE_SIGNATURE,
            GasEffect::delays(&queued_transfer(1, 1))
        ),
        GasAmount(52_244 + 20_000 + 500 + 20_000)
    );
    // What the request pays beside the gas of being included is the weight of its row.
    let sixteen = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: transfers(16),
    });
    let heaviest = queued_transfer(16, 16);
    assert_eq!(
        action_gas(&sixteen, ONE_SIGNATURE, GasEffect::delays(&heaviest)).checked_sub(action_gas(
            &sixteen,
            ONE_SIGNATURE,
            GasEffect::NOTHING
        )),
        Some(delayed_transfer_weight(&heaviest))
    );
    assert_eq!(delayed_transfer_weight(&heaviest), GasAmount(348_000));
    // A transfer that waits costs the row more than the same transfer paid in its block.
    let Action::Transfer {
        transfers: sixteen_transfers,
        ..
    } = &sixteen.action
    else {
        unreachable!("the body was built with transfers");
    };
    assert_eq!(
        action_gas(&sixteen, ONE_SIGNATURE, GasEffect::delays(&heaviest)).checked_sub(action_gas(
            &sixteen,
            ONE_SIGNATURE,
            GasEffect::pays(sixteen_transfers, |_| false)
        )),
        Some(GasAmount(20_000))
    );
}

#[test]
fn test_complete_policy_is_charged_for_the_body_and_the_written_bytes() {
    let proposal = policy(1);
    let len = proposal.encode().len();
    let change = tx_body(Action::ChangePolicy {
        triplet_index: first(),
        proposed_policy: proposal.clone(),
    });
    assert_eq!(change.encoded_len(), 60 + len);
    let expected = GasAmount(50_000 + 500 + 60 * 16 + u64::try_from(len).unwrap() * (16 + 64));
    assert_eq!(action_least_gas(&change), expected);
    assert_eq!(action_max_gas(&change, ONE_SIGNATURE), expected);
    assert_eq!(
        action_gas(&change, ONE_SIGNATURE, GasEffect::writes(&proposal)),
        expected
    );
}

#[test]
fn test_signature_charge_counts_both_roles() {
    let signers = RoleLists::new(
        BoundedVec::new(vec![key(1), key(2)]).unwrap(),
        BoundedVec::new(vec![key(1)]).unwrap(),
    )
    .unwrap();
    assert_eq!(num_required_signatures(&signers), NumRequiredSignatures(3));
}

#[test]
fn test_maximum_bounds_two_full_roles_and_the_heaviest_effect() {
    assert_eq!(
        KIND_GAS_MAX,
        GasAmount(18 * 50_000 + u64::try_from(MAX_TX_BODY_BYTES).unwrap() * 16 + 500 + 348_000)
    );
}

#[test]
fn test_max_transfer_gas_includes_a_record_per_recipient() {
    let batch = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: transfers(3),
    });
    let least = GasAmount(50_000 + 205 * 16 + 500 + 3 * 500);
    assert_eq!(action_least_gas(&batch), least);
    assert_eq!(
        action_max_gas(&batch, NumRequiredSignatures(2)),
        GasAmount(least.0 + 50_000 + 20_000 + 3 * 20_000)
    );
}

#[test]
fn test_least_and_max_alert_cost() {
    let alert = tx_body(Action::Alert {
        level: Delay::TwoHours,
    });
    assert_eq!(action_least_gas(&alert), GasAmount(51_460));
    assert_eq!(
        action_max_gas(&alert, NumRequiredSignatures(2)),
        GasAmount(101_460)
    );
}

#[test]
fn test_the_max_cost_of_an_action_is_its_transfers_and_its_gas_at_its_price() {
    // Transfers of 1 and 2, at a price of 5.
    let two = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: transfers(2),
    });
    assert_eq!(
        action_max_cost(&two, GasAmount(1_000)),
        Some(Amount(3 + 1_000 * 5))
    );
    // At its most gas: a body of 157 bytes, a row, two credits and two new records.
    let gas = action_max_gas(&two, ONE_SIGNATURE);
    assert_eq!(
        gas,
        GasAmount(50_000 + 157 * 16 + 500 + 20_000 + 2 * 500 + 2 * 20_000)
    );
    assert_eq!(gas, GasAmount(114_012));
    assert_eq!(action_max_cost(&two, gas), Some(Amount(3 + 114_012 * 5)));
    assert_eq!(action_max_cost(&two, gas), Some(Amount(570_063)));
    // A change and an alert move nothing: the gas at the price.
    let change = tx_body(Action::ChangePolicy {
        triplet_index: first(),
        proposed_policy: policy(2),
    });
    assert_eq!(
        action_max_cost(&change, GasAmount(1_000)),
        Some(Amount(5_000))
    );
    let alert = tx_body(Action::Alert {
        level: Delay::TwoHours,
    });
    assert_eq!(
        action_max_cost(&alert, GasAmount(1_000)),
        Some(Amount(5_000))
    );
    // At a price of 0: the transfers alone.
    let free = TxBody {
        price: GasPrice(0),
        ..two
    };
    assert_eq!(action_max_cost(&free, GasAmount(1_000)), Some(Amount(3)));
}

#[test]
fn test_the_max_cost_of_an_action_that_overflows_is_none() {
    // The fees alone overflow.
    let huge_price = TxBody {
        price: GasPrice(u128::MAX / 2),
        ..tx_body(Action::Alert {
            level: Delay::TwoHours,
        })
    };
    assert_eq!(action_max_cost(&huge_price, GasAmount(3)), None);
    // The transfers alone overflow.
    let huge_transfers = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: Transfers::new(vec![transfer(1, u128::MAX), transfer(2, 1)])
            .expect("two transfers"),
    });
    assert_eq!(action_max_cost(&huge_transfers, GasAmount(0)), None);
    // Each fits, and their sum does not: u128::MAX transferred and a fee of 5.
    let at_the_limit = tx_body(Action::Transfer {
        triplet_index: first(),
        transfers: Transfers::new(vec![transfer(1, u128::MAX)]).expect("one transfer"),
    });
    assert_eq!(
        action_max_cost(&at_the_limit, GasAmount(0)),
        Some(Amount(u128::MAX))
    );
    assert_eq!(action_max_cost(&at_the_limit, GasAmount(1)), None);
}

/// An effect an action can have in some state: a transfer pays in its block or waits, a
/// change writes a policy, an alert does nothing more.
fn arb_effect_of(action: &Action) -> BoxedStrategy<GasEffect> {
    match action {
        Action::Transfer { transfers, .. } => {
            let num_transfers =
                u8::try_from(transfers.len()).expect("at most MAX_RECIPIENTS transfers");
            prop_oneof![
                (0..=num_transfers).prop_map(move |num_records_paid_for| {
                    GasEffect(Effect::DelaysTransfers {
                        num_transfers,
                        num_records_paid_for,
                    })
                }),
                (0..=num_transfers).prop_map(move |num_created_records| {
                    GasEffect(Effect::PaysTransfers {
                        num_transfers,
                        num_created_records,
                    })
                }),
            ]
            .boxed()
        }
        Action::ChangePolicy {
            proposed_policy: proposal,
            ..
        } => Just(GasEffect::writes(proposal)).boxed(),
        Action::Alert { .. } => Just(GasEffect::NOTHING).boxed(),
    }
}

fn arb_action_and_effect() -> impl Strategy<Value = (TxBody, GasEffect)> {
    let action = prop_oneof![
        (0..=MAX_RECIPIENTS).prop_map(|count| Action::Transfer {
            triplet_index: first(),
            transfers: transfers(count)
        }),
        (1..=12u8).prop_map(|count| Action::ChangePolicy {
            triplet_index: first(),
            proposed_policy: policy(count)
        }),
        prop::sample::select(vec![Delay::Zero, Delay::TwoHours, Delay::TwoWeeks])
            .prop_map(|level| Action::Alert { level }),
    ];
    (
        action,
        prop::option::of(any::<[u8; METADATA_BYTES]>().prop_map(Metadata)),
    )
        .prop_flat_map(|(action, metadata)| {
            arb_effect_of(&action).prop_map(move |effect| {
                (
                    TxBody {
                        metadata,
                        ..tx_body(action.clone())
                    },
                    effect,
                )
            })
        })
}

proptest! {
    /// The Gas rule can hold every transaction to `KIND_GAS_MAX`: no body, no state and no
    /// number of signatures the state can ask for gives more.
    #[test]
    fn test_no_transaction_of_the_kinds_is_above_their_gas_max(
        (body, effect) in arb_action_and_effect(),
        num_signatures in 1u16..=MAX_SIGNATURES,
    ) {
        let gas = action_gas(&body, NumRequiredSignatures(num_signatures), effect);
        prop_assert!(gas <= KIND_GAS_MAX, "{gas} for {effect:?}");
        let of_the_effect = match effect.0 {
            Effect::Nothing => 0,
            Effect::DelaysTransfers { num_transfers, num_records_paid_for } => {
                20_000 + u64::from(num_transfers) * 500 + u64::from(num_records_paid_for) * 20_000
            }
            Effect::PaysTransfers { num_transfers, num_created_records } => {
                u64::from(num_transfers) * 500 + u64::from(num_created_records) * 20_000
            }
            Effect::WritesPolicy { num_policy_bytes } => {
                u64::from(num_policy_bytes) * 64
            }
        };
        prop_assert_eq!(
            gas,
            GasAmount(
                u64::from(num_signatures) * 50_000
                    + u64::try_from(body.encode().len()).unwrap() * 16
                    + 500
                    + of_the_effect
            )
        );
    }

    /// The least gas and the most gas bound the gas of an action in every state: whatever
    /// effect it has, and however many signatures the state asks for, which are at least the
    /// fewest its body allows.
    #[test]
    fn test_the_gas_of_an_action_is_within_its_bounds_in_every_state(
        (body, effect) in arb_action_and_effect(),
        num_signatures in 1u16..=MAX_SIGNATURES,
    ) {
        let num_signatures = NumRequiredSignatures(num_signatures);
        let gas = action_gas(&body, num_signatures, effect);
        let least = action_least_gas(&body);
        let most = action_max_gas(&body, num_signatures);
        prop_assert!(least <= gas, "{least} above {gas} for {effect:?}");
        prop_assert!(gas <= most, "{gas} above {most} for {effect:?}");
        prop_assert!(most <= KIND_GAS_MAX, "{most}");
        // The least gas of a transfer, written out: the fewest signatures, the body, the
        // payer's balance change, and its credits to existing
        // records. Some state gives it exactly this.
        if let Action::Transfer { transfers, .. } = &body.action {
            let fewest_signatures = 1;
            let credits = u64::try_from(transfers.len()).unwrap() * 500;
            prop_assert_eq!(
                least,
                GasAmount(
                    fewest_signatures * 50_000
                        + u64::try_from(body.encode().len()).unwrap() * 16
                        + 500
                        + credits
                )
            );
        }
    }

    /// The weight of every row is its formula, within the heaviest, and a record more is
    /// heavier by a record.
    #[test]
    fn test_no_delayed_transfer_is_heavier_than_the_heaviest(
        num_transfers in 0..=MAX_RECIPIENTS,
        num_records in any::<prop::sample::Index>(),
    ) {
        let num_records_paid_for =
            u8::try_from(num_records.index(num_transfers + 1)).expect("at most the recipients");
        let weight = delayed_transfer_weight(&queued_transfer(num_transfers, num_records_paid_for));
        prop_assert_eq!(
            weight,
            GasAmount(
                20_000 + 500 * u64::try_from(num_transfers).unwrap() + 20_000 * u64::from(num_records_paid_for)
            )
        );
        prop_assert!(weight <= MAX_DELAYED_TRANSFER_WEIGHT);
    }


}
