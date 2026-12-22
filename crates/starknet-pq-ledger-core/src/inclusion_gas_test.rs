//! Inclusion gas examples from `docs/agents/GAS_PRICING.md`.

use crate::inclusion_gas::{
    InclusionGasContext, calculate, max_watchers, signer_gas, upper_bound_with_signers,
};
use crate::transaction::MAX_RECIPIENTS;
use crate::{
    AccountPolicy, Action, Address, Amount, BoundedVec, Delay, Digest, GasAmount, GasPrice,
    LogicalKey, MAX_GUARDIAN_SIGNATURES, MAX_LOGICAL_KEYS, MAX_TX_GAS, Metadata, Nonce,
    OverCapError, PolicyRef, PublicKey, RoleLists, SignatureScheme, TransactionVersion, Transfer,
    Transfers, Triplet, TripletIndex, TxBody, action_max_cost,
};

const INITIAL: InclusionGasContext<'static> = InclusionGasContext::INITIAL;

fn body(action: Action) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: Address(Digest([0xff; 32])),
        nonce: Nonce(0),
        price: GasPrice(100_000_000_000),
        action,
        metadata: None,
    }
}

fn payment(count: u8) -> TxBody {
    let recipients = (1..=count).map(|index| Transfer {
        recipient: Address(Digest([index; 32])),
        amount: Amount(1),
    });
    body(Action::Transfer {
        triplet_index: TripletIndex::new(0).unwrap(),
        transfers: Transfers::new(recipients.collect()).unwrap(),
    })
}

fn keys(scheme: SignatureScheme, count: u8) -> Vec<PublicKey> {
    (1..=count)
        .map(|index| PublicKey::new(scheme, &[index; 32]).unwrap())
        .collect()
}

fn blake_signers(num_owners: u8, num_guardians: u8) -> RoleLists<PublicKey> {
    RoleLists::new(
        BoundedVec::new(keys(SignatureScheme::SlhBlake2s128s, num_owners)).unwrap(),
        BoundedVec::new(keys(SignatureScheme::SlhBlake2s128s, num_guardians)).unwrap(),
    )
    .unwrap()
}

#[test]
fn test_standard_payment_charges_for_missing_accounts_even_when_delayed() {
    let body = payment(2);
    let signers = blake_signers(3, 0);
    assert_eq!(body.encoded_len(), 157);
    assert_eq!(
        upper_bound_with_signers(&body, &signers),
        GasAmount(2_319_196)
    );
    let worst = InclusionGasContext {
        num_watchers: 12,
        num_new_recipients: 2,
        delayed: true,
        ..INITIAL
    };
    assert_eq!(
        calculate(&body, &signers, worst),
        Ok(upper_bound_with_signers(&body, &signers))
    );
    for (num_new_recipients, delayed, gas) in [
        (0, false, 155_196),
        (1, false, 1_155_196),
        (0, true, 275_196),
        (1, true, 1_275_196),
        (2, true, 2_275_196),
    ] {
        let context = InclusionGasContext {
            num_watchers: 1,
            num_new_recipients,
            delayed,
            ..INITIAL
        };
        assert_eq!(calculate(&body, &signers, context), Ok(GasAmount(gas)));
    }
}

#[test]
fn test_moving_signatures_to_the_guardian_adds_one_lookup() {
    let body = payment(2);
    let context = InclusionGasContext {
        num_watchers: 1,
        ..INITIAL
    };
    for (num_owners, num_guardians) in [(2, 1), (1, 2), (0, 3)] {
        let signers = blake_signers(num_owners, num_guardians);
        assert_eq!(calculate(&body, &signers, context), Ok(GasAmount(155_696)));
        assert_eq!(
            upper_bound_with_signers(&body, &signers),
            GasAmount(2_343_696)
        );
    }
}

#[test]
fn test_mixed_roles_pay_by_scheme_and_metadata_costs_512_gas() {
    let mut sender = keys(SignatureScheme::SlhDsaSha2_128s, 1);
    sender.extend(keys(SignatureScheme::SlhBlake2s128s, 1));
    let mut guardian = keys(SignatureScheme::SlhBlake2s128f, 1);
    guardian.extend(keys(SignatureScheme::SlhDsaSha2_128f, 1));
    let signers = RoleLists::new(
        BoundedVec::new(sender).unwrap(),
        BoundedVec::new(guardian).unwrap(),
    )
    .unwrap();
    let mut body = payment(0);
    assert_eq!(calculate(&body, &signers, INITIAL), Ok(GasAmount(390_008)));
    body.metadata = Some(Metadata([1; 32]));
    assert_eq!(calculate(&body, &signers, INITIAL), Ok(GasAmount(390_520)));
    for (scheme, gas) in [
        (SignatureScheme::SlhBlake2s128s, 48_384),
        (SignatureScheme::SlhDsaSha2_128s, 58_384),
        (SignatureScheme::SlhBlake2s128f, 127_616),
        (SignatureScheme::SlhDsaSha2_128f, 152_616),
    ] {
        assert_eq!(signer_gas(scheme), GasAmount(gas));
    }
}

fn policy(count: u8) -> AccountPolicy {
    let keys = keys(SignatureScheme::SlhBlake2s128s, count)
        .into_iter()
        .map(|key| LogicalKey::new(key, None).unwrap())
        .collect();
    let rows = BoundedVec::new(vec![Triplet::INITIAL]).unwrap();
    AccountPolicy::new(
        BoundedVec::new(keys).unwrap(),
        rows.clone(),
        rows,
        None,
        BoundedVec::new(vec![]).unwrap(),
        None,
        None,
    )
    .unwrap()
}

#[test]
fn test_only_growth_beyond_the_active_policy_pays_the_new_byte_price() {
    let small = policy(1);
    let large = policy(12);
    assert_eq!((small.encoded_len(), large.encoded_len()), (47, 421));
    for (active_policy, proposed_policy, gas) in [
        (PolicyRef::Initial, &large, 1_919_820),
        (PolicyRef::Stored(&large), &large, 165_388),
        (PolicyRef::Stored(&large), &small, 63_660),
        (PolicyRef::Stored(&small), &large, 835_596),
    ] {
        let body = body(Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).unwrap(),
            proposed_policy: proposed_policy.clone(),
        });
        let context = InclusionGasContext {
            active_policy,
            ..INITIAL
        };
        assert_eq!(
            calculate(&body, &blake_signers(1, 0), context),
            Ok(GasAmount(gas))
        );
    }
}

#[test]
fn test_known_signers_bound_for_a_policy_change_and_an_alert() {
    let signers = blake_signers(1, 0);
    let change = body(Action::ChangePolicy {
        triplet_index: TripletIndex::new(0).unwrap(),
        proposed_policy: policy(12),
    });
    let alert = body(Action::Alert { level: Delay::Zero });
    // The bound maximizes policy cost and watcher reads independently.
    // A first policy has no watchers, so it cannot incur both maxima at once.
    for (body, num_watchers, gas) in [(change, 12, 1_967_820), (alert, 6, 79_876)] {
        let context = InclusionGasContext {
            num_watchers,
            ..INITIAL
        };
        assert_eq!(upper_bound_with_signers(&body, &signers), GasAmount(gas));
        assert_eq!(calculate(&body, &signers, context), Ok(GasAmount(gas)));
    }
}

#[test]
fn test_full_roles_and_all_three_watcher_sets_price_a_maximal_transfer() {
    let mut body = payment(u8::try_from(MAX_RECIPIENTS).unwrap());
    body.metadata = Some(Metadata([1; 32]));
    let context = InclusionGasContext {
        num_watchers: max_watchers(&body.action, true),
        num_new_recipients: MAX_RECIPIENTS,
        delayed: true,
        ..INITIAL
    };
    let num_owners = u8::try_from(MAX_LOGICAL_KEYS).unwrap();
    let num_guardians = u8::try_from(MAX_GUARDIAN_SIGNATURES).unwrap();
    let full_roles = |owner_scheme, guardian_scheme| {
        RoleLists::new(
            BoundedVec::new(keys(owner_scheme, num_owners)).unwrap(),
            BoundedVec::new(keys(guardian_scheme, num_guardians)).unwrap(),
        )
        .unwrap()
    };
    // Each key contributes independently. Test every pair of schemes at the role caps.
    for owner_scheme in SignatureScheme::ALL {
        for guardian_scheme in SignatureScheme::ALL {
            let signers = full_roles(owner_scheme, guardian_scheme);
            let gas = calculate(&body, &signers, context).unwrap();
            assert!(
                gas <= MAX_TX_GAS,
                "{owner_scheme:?} owner and {guardian_scheme:?} guardian cost {gas:?}, above {MAX_TX_GAS:?}"
            );
        }
    }
    let scheme = SignatureScheme::SlhDsaSha2_128f;
    let signers = full_roles(scheme, scheme);
    assert_eq!(calculate(&body, &signers, context), Ok(MAX_TX_GAS));
    let watcher_cap = context.num_watchers;
    for (num_watchers, num_new_recipients, cap) in [
        (watcher_cap + 1, MAX_RECIPIENTS, watcher_cap),
        (watcher_cap, MAX_RECIPIENTS + 1, MAX_RECIPIENTS),
        (watcher_cap + 1, MAX_RECIPIENTS + 1, watcher_cap),
    ] {
        let excess = InclusionGasContext {
            num_watchers,
            num_new_recipients,
            ..context
        };
        assert_eq!(
            calculate(&body, &signers, excess),
            Err(OverCapError { len: cap + 1, cap })
        );
    }
}

#[test]
fn test_sender_only_watcher_limits_include_history_and_applicable_delay_reads() {
    let signers = blake_signers(1, 0);
    let alert = body(Action::Alert { level: Delay::Zero });
    for (body, cap, gas) in [(payment(0), 12, 98_892), (alert, 6, 79_876)] {
        let context = InclusionGasContext {
            num_watchers: cap,
            ..INITIAL
        };
        assert_eq!(calculate(&body, &signers, context), Ok(GasAmount(gas)));
        let excess = InclusionGasContext {
            num_watchers: cap + 1,
            ..context
        };
        assert_eq!(
            calculate(&body, &signers, excess),
            Err(OverCapError { len: cap + 1, cap })
        );
    }
}

#[test]
fn test_alert_gas_is_flat_and_an_unrepresentable_fee_is_rejected() {
    for level in [Delay::Zero, Delay::TwoHours] {
        let mut alert = body(Action::Alert { level });
        let gas = calculate(&alert, &blake_signers(1, 0), INITIAL).unwrap();
        assert_eq!(gas, GasAmount(55_876));
        let units = u128::from(gas.0);
        let max_price = u128::MAX / units;
        alert.price = GasPrice(max_price);
        assert_eq!(
            action_max_cost(&alert, gas),
            Some(Amount(units * max_price))
        );
        alert.price = GasPrice(max_price + 1);
        assert_eq!(action_max_cost(&alert, gas), None);
    }
}

#[test]
fn test_empty_payment_includes_both_role_counts() {
    let empty = payment(0);
    assert_eq!(
        calculate(&empty, &blake_signers(1, 0), INITIAL),
        Ok(GasAmount(50_892))
    );
}
