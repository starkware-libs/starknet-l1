//! Gas and the required balance, with the expected values worked out by hand from the
//! documented costs.

use proptest::prelude::*;

use crate::encoding::BoundedVec;
use crate::gas::{MAX_TX_GAS, action_max_cost, num_new_recipients};
use crate::inclusion_gas::{self, upper_bound_with_signers};
use crate::metadata::{METADATA_BYTES, Metadata};
use crate::transaction::{Action, MAX_RECIPIENTS, TransactionVersion, TxBody};
use crate::{
    AccountPolicy, Delay, LogicalKey, MAX_GUARDIAN_SIGNATURES, MAX_LOGICAL_KEYS, MAX_WATCHERS,
    PolicyRef, PublicKey, RoleLists, SignatureScheme, TokenId, Triplet, TripletIndex,
};
use crate::{Address, Amount, Digest, GasAmount, GasPrice, Nonce, Transfer, Transfers};

fn transfer(index: u8, amount: u128) -> Transfer {
    Transfer {
        recipient: Address(Digest([index; 32])),
        amount: Amount(amount),
    }
}

fn first() -> TripletIndex {
    TripletIndex::new(0).unwrap()
}
fn key(seed: u8) -> PublicKey {
    PublicKey::new(SignatureScheme::SlhBlake2s128s, &[seed; 32]).unwrap()
}
fn policy(count: u16) -> AccountPolicy {
    let keys = (1..=count)
        .map(|n| LogicalKey::new(key(u8::try_from(n).unwrap()), None).unwrap())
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
fn test_only_absent_recipients_count_toward_creation() {
    let batch = transfers(3);
    let [first, _, _] = batch.as_slice() else {
        panic!("the test batch has three transfers");
    };
    assert_eq!(
        num_new_recipients(batch.as_slice(), |id| *id == first.recipient),
        2
    );
    assert_eq!(num_new_recipients(&[], |_| false), 0);
}

#[test]
fn test_the_max_cost_of_an_action_is_its_transfers_and_its_gas_at_its_price() {
    // Transfers of 1 and 2, at a price of 5.
    let two = tx_body(Action::Transfer {
        triplet_index: first(),
        token_id: TokenId::Strk,
        transfers: transfers(2),
    });
    assert_eq!(
        action_max_cost(&two, GasAmount(1_000)),
        Some(Amount(3 + 1_000 * 5))
    );
    let gas = upper_bound_with_signers(&two, &RoleLists::from_single_signers(Some(key(1)), None));
    // Both recipients absent, a delayed request and twelve distinct watchers.
    assert_eq!(gas, GasAmount(2_230_348));
    assert_eq!(action_max_cost(&two, gas), Some(Amount(3 + 2_230_348 * 5)));
    // A change and an alert move nothing: the gas at the price.
    let change = tx_body(Action::ChangePolicy {
        triplet_index: first(),
        stop_actions: true,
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
        token_id: TokenId::Strk,
        transfers: Transfers::new(vec![transfer(1, u128::MAX), transfer(2, 1)])
            .expect("two transfers"),
    });
    assert_eq!(action_max_cost(&huge_transfers, GasAmount(0)), None);
    // Each fits, and their sum does not: u128::MAX transferred and a fee of 5.
    let at_the_limit = tx_body(Action::Transfer {
        triplet_index: first(),
        token_id: TokenId::Strk,
        transfers: Transfers::new(vec![transfer(1, u128::MAX)]).expect("one transfer"),
    });
    assert_eq!(
        action_max_cost(&at_the_limit, GasAmount(0)),
        Some(Amount(u128::MAX))
    );
    assert_eq!(action_max_cost(&at_the_limit, GasAmount(1)), None);
}

fn arb_body() -> impl Strategy<Value = TxBody> {
    let action = prop_oneof![
        (0..=MAX_RECIPIENTS).prop_map(|count| Action::Transfer {
            triplet_index: first(),
            token_id: TokenId::Strk,
            transfers: transfers(count)
        }),
        (1..=MAX_LOGICAL_KEYS).prop_map(|count| Action::ChangePolicy {
            triplet_index: first(),
            stop_actions: true,
            proposed_policy: policy(count)
        }),
        prop::sample::select(vec![Delay::Zero, Delay::TwoHours, Delay::TwoWeeks])
            .prop_map(|level| Action::Alert { level }),
    ];
    (
        action,
        prop::option::of(any::<[u8; METADATA_BYTES]>().prop_map(Metadata)),
    )
        .prop_map(|(action, metadata)| TxBody {
            metadata,
            ..tx_body(action)
        })
}

proptest! {
    #[test]
    fn test_gas_bounds_cover_signer_and_state_changes(
        body in arb_body(),
        num_owners in 1..=MAX_LOGICAL_KEYS,
        num_guardians in 0..=MAX_GUARDIAN_SIGNATURES,
        scheme in prop::sample::select(SignatureScheme::ALL.to_vec()),
        num_active_keys in 0..=MAX_LOGICAL_KEYS,
        delayed in any::<bool>(),
        num_new_recipients in 0usize..=MAX_RECIPIENTS,
        num_watchers in 0..=3 * usize::from(MAX_WATCHERS),
    ) {
        let keys = |count| {
            (1..=count)
                .map(|i| PublicKey::new(scheme, &[u8::try_from(i).unwrap(); 32]).unwrap())
                .collect()
        };
        let alert = matches!(body.action, Action::Alert { .. });
        // Alert authorization rejects guardian entries, so its upper bound covers senders only.
        let num_guardians = if alert { 0 } else { num_guardians };
        let signers = RoleLists::new(
            BoundedVec::new(keys(num_owners)).unwrap(),
            BoundedVec::new(keys(num_guardians)).unwrap(),
        )
        .unwrap();
        let current_policy = (num_active_keys > 0).then(|| policy(num_active_keys));
        let has_guardian = !signers.guardian().is_empty();
        let watcher_cap = inclusion_gas::max_watchers(&body.action, has_guardian);
        let state = inclusion_gas::InclusionGasContext {
            active_policy: current_policy
                .as_ref()
                .map_or(PolicyRef::Initial, PolicyRef::Stored),
            num_watchers: num_watchers.min(watcher_cap),
            num_new_recipients: match &body.action {
                Action::Transfer { transfers, .. } => num_new_recipients.min(transfers.len()),
                Action::ChangePolicy { .. } | Action::Alert { .. } => 0,
            },
            delayed,
        };
        let gas = inclusion_gas::calculate(&body, &signers, state).unwrap();
        let signed_gas_bound = upper_bound_with_signers(&body, &signers);
        prop_assert!(gas <= signed_gas_bound);
        prop_assert!(signed_gas_bound <= MAX_TX_GAS);
    }
}
