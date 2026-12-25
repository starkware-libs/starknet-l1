#[cfg(feature = "serde")]
use serde_json::json;

#[cfg(feature = "serde")]
use crate::to_prefixed_hex;

use crate::{
    AccountPolicy, Address, Amount, BoundedVec, DEFAULT_DELAYED_FEE_CAP, DecodeError, Delay,
    Encode, LogicalKey, PolicyError, PolicyRef, PublicKey, SignatureScheme, Triplet, decode_exact,
};

const SHA: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const BLAKE: SignatureScheme = SignatureScheme::SlhBlake2s128s;

#[test]
fn test_policy_encoding_has_single_byte_counts_and_explicit_absences() {
    let mut bytes = vec![1, 1, 1];
    bytes.extend([1; 32]);
    bytes.extend([1, 0, 1, 0, 1, 0, 1, 0, 0, 0, 1, 1, 0]);
    bytes.extend(DEFAULT_DELAYED_FEE_CAP.0.to_le_bytes());
    assert_eq!(policy().encode(), bytes);
    assert_eq!(decode_exact::<AccountPolicy>(&bytes), Ok(policy()));
    bytes.push(0);
    assert_eq!(
        decode_exact::<AccountPolicy>(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    bytes.truncate(bytes.len() - 2);
    assert_eq!(
        decode_exact::<AccountPolicy>(&bytes),
        Err(DecodeError::UnexpectedEnd {
            needed: 16,
            remaining: 15
        })
    );
}

#[test]
fn test_full_policy_round_trips_and_preserves_both_triplet_orders() {
    let policy = AccountPolicy::new(
        list((1..=12).map(|index| key(index, Some(index))).collect()),
        list(
            (7..=12)
                .rev()
                .map(|count| Triplet::new(false, count, Delay::OneWeek).unwrap())
                .collect(),
        ),
        list(
            (0..6)
                .map(|count| Triplet::new(true, count, Delay::EightWeeks).unwrap())
                .collect(),
        ),
        Some([8; 32].into()),
        list((1..=6).map(|index| [index; 32].into()).collect()),
        Some(6),
        Some(12),
    )
    .unwrap()
    .with_delayed_fee_cap(Amount(u128::MAX))
    .unwrap();
    let bytes = policy.encode();
    assert_eq!(bytes.len(), 1089);
    assert_eq!(decode_exact::<AccountPolicy>(&bytes), Ok(policy));
}

#[test]
fn test_replacing_the_keys_keeps_the_delayed_fee_cap() {
    let replacement = PublicKey::new(SHA, &[2; 32]).unwrap();
    let cap = Amount(7);
    assert_eq!(
        policy()
            .with_delayed_fee_cap(cap)
            .unwrap()
            .with_single_key(replacement.clone()),
        AccountPolicy::single_key(replacement).with_delayed_fee_cap(cap)
    );
}

#[test]
fn test_a_zero_fee_cap_needs_a_policy_that_can_delay_no_transfer() {
    // The delay of a policy change does not count: only a transfer waits under the cap.
    let immediate = AccountPolicy {
        change_policy_triplets: list(vec![Triplet::new(false, 1, Delay::OneDay).unwrap()]),
        ..policy()
    };
    let zero_cap = immediate.with_delayed_fee_cap(Amount(0)).unwrap();
    assert_eq!(zero_cap.delayed_fee_cap(), Amount(0));
    assert_eq!(
        decode_exact::<AccountPolicy>(&zero_cap.encode()),
        Ok(zero_cap)
    );

    let one_delayed_rule = AccountPolicy {
        transfer_triplets: list(vec![
            owner(),
            Triplet::new(false, 1, Delay::TenMinutes).unwrap(),
        ]),
        ..policy()
    };
    let watched = AccountPolicy {
        watchers: list(vec![Address::from([5; 32])]),
        ..policy()
    };
    for delaying in [one_delayed_rule, watched] {
        assert_eq!(
            delaying.clone().with_delayed_fee_cap(Amount(0)),
            Err(PolicyError::ZeroDelayedFeeCap)
        );
        let smallest_cap = delaying.with_delayed_fee_cap(Amount(1)).unwrap();
        assert_eq!(smallest_cap.delayed_fee_cap(), Amount(1));
    }
}

#[test]
fn test_excessive_count_fails_before_reading_the_first_key() {
    assert_eq!(
        decode_exact::<AccountPolicy>(&[13]),
        Err(DecodeError::LengthOverCap {
            type_name: "AccountPolicy.keys",
            len: 13,
            cap: 12,
        })
    );
}

#[test]
fn test_excessive_watcher_count_fails_before_reading_the_first_address() {
    let policy = policy();
    let bytes = [
        policy.keys.encode(),
        policy.transfer_triplets.encode(),
        policy.change_policy_triplets.encode(),
        vec![0, 7], // No guardian, seven watchers.
    ]
    .concat();
    assert_eq!(
        decode_exact::<AccountPolicy>(&bytes),
        Err(DecodeError::LengthOverCap {
            type_name: "AccountPolicy.watchers",
            len: 7,
            cap: 6,
        })
    );
}

#[test]
fn test_decode_checks_the_same_invariants_as_construction() {
    let invalid_rows = [
        (
            AccountPolicy {
                keys: list(vec![]),
                ..policy()
            },
            PolicyError::NoKeys,
        ),
        (
            AccountPolicy {
                keys: list(vec![key(2, None), key(1, None)]),
                ..policy()
            },
            PolicyError::KeyOrder,
        ),
        (
            AccountPolicy {
                keys: list(vec![key(1, Some(3)), key(2, Some(3))]),
                ..policy()
            },
            PolicyError::RepeatedSlot,
        ),
        (
            AccountPolicy {
                transfer_triplets: list(vec![]),
                ..policy()
            },
            PolicyError::NoTriplets,
        ),
        (
            AccountPolicy {
                change_policy_triplets: list(vec![owner(), owner()]),
                ..policy()
            },
            PolicyError::RepeatedTriplet,
        ),
        (
            AccountPolicy {
                transfer_triplets: list(vec![Triplet::new(false, 2, Delay::Zero).unwrap()]),
                ..policy()
            },
            PolicyError::OwnerThreshold {
                threshold: 2,
                num_keys: 1,
            },
        ),
        (
            AccountPolicy {
                change_policy_triplets: list(vec![Triplet::new(true, 0, Delay::OneDay).unwrap()]),
                ..policy()
            },
            PolicyError::MissingGuardian,
        ),
        (
            AccountPolicy {
                transfer_triplets: list(vec![Triplet::new(false, 1, Delay::TwoWeeks).unwrap()]),
                ..policy()
            },
            PolicyError::TransferDelay,
        ),
        (
            AccountPolicy {
                watchers: list(vec![[1; 32].into(), [1; 32].into()]),
                ..policy()
            },
            PolicyError::WatcherOrder,
        ),
        (
            AccountPolicy {
                threshold_as_guardian: Some(0),
                ..policy()
            },
            PolicyError::RoleThreshold {
                threshold: 0,
                num_keys: 1,
            },
        ),
        (
            AccountPolicy {
                threshold_as_watcher: Some(2),
                ..policy()
            },
            PolicyError::RoleThreshold {
                threshold: 2,
                num_keys: 1,
            },
        ),
        (
            AccountPolicy {
                watchers: list(vec![[1; 32].into()]),
                delayed_fee_cap: Amount(0),
                ..policy()
            },
            PolicyError::ZeroDelayedFeeCap,
        ),
    ];
    for (row, error) in invalid_rows {
        assert_eq!(
            decode_exact::<AccountPolicy>(&row.encode()),
            Err(DecodeError::Invalid {
                type_name: "AccountPolicy",
                reason: error.reason(),
            })
        );
    }
}

#[test]
fn test_an_account_can_watch_itself_but_not_guard_itself() {
    let sender = Address::from([1; 32]);
    let mut proposal = AccountPolicy::new(
        list(vec![key(1, Some(2)), key(3, None)]),
        list(vec![owner()]),
        list(vec![owner()]),
        None,
        list(vec![sender]),
        None,
        None,
    )
    .unwrap();
    assert_eq!(proposal.check_for_account(sender), Ok(()));
    proposal.guardian = Some(sender);
    assert_eq!(
        proposal.check_for_account(sender),
        Err(PolicyError::SelfGuardian)
    );
}

#[test]
fn test_initial_policy_has_no_watcher_authority_and_an_explicit_absence_disables_guardianship() {
    let initial = PolicyRef::Initial;
    assert_eq!(initial.transfer_triplets(), &[owner()]);
    assert_eq!(initial.change_policy_triplets(), &[owner()]);
    assert_eq!(initial.guardian(), None);
    assert!(initial.watchers().is_empty());
    assert_eq!(initial.threshold_as_guardian(), Some(1));
    assert_eq!(initial.threshold_as_watcher(), None);
    let configured = AccountPolicy {
        threshold_as_guardian: None,
        threshold_as_watcher: Some(1),
        ..policy()
    };
    let stored = PolicyRef::Stored(&configured);
    assert_eq!(stored.threshold_as_guardian(), None);
    assert_eq!(stored.threshold_as_watcher(), Some(1));
}

#[cfg(feature = "serde")]
#[test]
fn test_a_policy_writes_each_key_as_a_pair_and_every_field_by_name() {
    let stored = AccountPolicy::new(
        list(vec![key(1, Some(2)), key(3, None)]),
        list(vec![Triplet::new(true, 2, Delay::TenMinutes).unwrap()]),
        list(vec![
            owner(),
            Triplet::new(false, 2, Delay::OneWeek).unwrap(),
        ]),
        Some(Address::from([4; 32])),
        list(vec![Address::from([5; 32])]),
        Some(2),
        Some(1),
    )
    .unwrap();
    let hex = |byte: u8| to_prefixed_hex(&[byte; 32]);
    let expected = json!({
        "keys": [
            [
                {"scheme": "slh_dsa_sha2_128s", "public_key": hex(1)},
                {"scheme": "slh_blake2s_128s", "public_key": hex(2)}
            ],
            [{"scheme": "slh_dsa_sha2_128s", "public_key": hex(3)}, null]
        ],
        "transfer_triplets": [
            {"guardian_required": true, "owner_threshold": 2, "delay_level": 1}
        ],
        "change_policy_triplets": [
            {"guardian_required": false, "owner_threshold": 1, "delay_level": 0},
            {"guardian_required": false, "owner_threshold": 2, "delay_level": 8}
        ],
        "guardian": hex(4),
        "watchers": [hex(5)],
        "threshold_as_guardian": 2,
        "threshold_as_watcher": 1,
        "delayed_fee_cap": "10000000000000000000000"
    });
    assert_eq!(serde_json::to_value(&stored).unwrap(), expected);
}

fn key(byte: u8, second: Option<u8>) -> LogicalKey {
    LogicalKey::new(
        PublicKey::new(SHA, &[byte; 32]).unwrap(),
        second.map(|value| PublicKey::new(BLAKE, &[value; 32]).unwrap()),
    )
    .unwrap()
}

fn list<T, const MAX: u16>(items: Vec<T>) -> BoundedVec<T, MAX> {
    BoundedVec::new(items).unwrap()
}

fn owner() -> Triplet {
    Triplet::new(false, 1, Delay::Zero).unwrap()
}

fn policy() -> AccountPolicy {
    AccountPolicy::new(
        list(vec![key(1, None)]),
        list(vec![owner()]),
        list(vec![owner()]),
        None,
        list(vec![]),
        Some(1),
        None,
    )
    .unwrap()
}
