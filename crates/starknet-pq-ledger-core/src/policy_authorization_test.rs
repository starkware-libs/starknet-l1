use crate::{
    AccountPolicy, Address, BoundedVec, Delay, LogicalKey, PolicyAction, PolicyRef, PublicKey,
    RoleLists, SchemeSet, SignaturePosition, SignatureScheme, SignerError, Triplet, TripletIndex,
};

const SHA: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;
const BLAKE: SignatureScheme = SignatureScheme::SlhBlake2s128s;

#[test]
fn test_initial_key_binds_the_address_and_cannot_issue_alerts() {
    let owner = key(SHA, 1);
    let sender = (owner.address(), PolicyRef::Initial);
    let entries = signers(vec![owner], vec![]);
    let check = |action, address, scheme| {
        entries.authorize(
            action,
            (address, sender.1),
            || None,
            SchemeSet::single(scheme),
            &[],
        )
    };
    assert_eq!(check(transfer(0), sender.0, SHA), Ok(Delay::Zero));
    assert_eq!(
        check(transfer(0), [0; 32].into(), SHA),
        Err(SignerError::UnauthorizedKey(SignaturePosition::Sender(0)))
    );
    assert_eq!(
        check(transfer(0), sender.0, BLAKE),
        Err(SignerError::WrongScheme(SignaturePosition::Sender(0)))
    );
    assert_eq!(
        check(transfer(1), sender.0, SHA),
        Err(SignerError::MissingTriplet {
            index: 1,
            num_rows: 1
        })
    );
    assert_eq!(
        check(PolicyAction::Alert, sender.0, SHA),
        Err(SignerError::WatcherDisabled)
    );
}

#[test]
fn test_exact_counts_and_scheme_selection_apply_to_any_subset_of_keys() {
    let active = policy([9; 32].into(), None);
    let check = |action, entries, unsafe_schemes: &[SignatureScheme]| {
        signers(entries, vec![]).authorize(
            action,
            ([8; 32].into(), PolicyRef::Stored(&active)),
            || None,
            SchemeSet::new(&[SHA, BLAKE]).unwrap(),
            unsafe_schemes,
        )
    };
    for (action, delay) in [
        (transfer(0), Delay::OneDay),
        (PolicyAction::Alert, Delay::Zero),
    ] {
        let primary = key(SHA, 1);
        let second = key(SHA, 2);
        let third = key(SHA, 3);
        let fallback = key(BLAKE, 1);
        assert_eq!(
            check(action, vec![second.clone(), third.clone()], &[]),
            Ok(delay)
        );
        assert_eq!(
            check(action, vec![primary.clone()], &[]),
            Err(SignerError::SenderCount {
                expected: 2,
                actual: 1
            })
        );
        assert_eq!(
            check(action, vec![primary.clone(), second.clone(), third], &[]),
            Err(SignerError::SenderCount {
                expected: 2,
                actual: 3
            })
        );
        assert_eq!(
            check(action, vec![primary.clone(), fallback.clone()], &[]),
            Err(SignerError::WrongScheme(SignaturePosition::Sender(1)))
        );
        assert_eq!(
            check(action, vec![primary, second.clone()], &[SHA]),
            Err(SignerError::WrongScheme(SignaturePosition::Sender(0)))
        );
        assert_eq!(check(action, vec![second, fallback], &[SHA]), Ok(delay));
    }
}

#[test]
fn test_guardian_counts_separately_and_does_not_consult_its_own_guardian() {
    let shared = key(SHA, 1);
    let guardian = shared.address();
    let owner = policy(guardian, None);
    let other = policy([6; 32].into(), Some(2));
    let disabled = policy([6; 32].into(), None);
    let check = |action, entries: RoleLists<PublicKey>, account| {
        entries.authorize(
            action,
            ([8; 32].into(), PolicyRef::Stored(&owner)),
            || account,
            SchemeSet::single(SHA),
            &[],
        )
    };
    let both = signers(vec![shared.clone()], vec![shared.clone(), key(SHA, 2)]);
    let configured = Some((guardian, PolicyRef::Stored(&other)));
    assert_eq!(
        check(transfer(1), both.clone(), configured),
        Ok(Delay::Zero)
    );
    assert_eq!(
        check(transfer(1), both.clone(), None),
        Err(SignerError::WrongGuardian)
    );
    assert_eq!(
        check(
            transfer(1),
            both.clone(),
            Some((guardian, PolicyRef::Stored(&disabled)))
        ),
        Err(SignerError::GuardianDisabled)
    );
    assert_eq!(
        check(PolicyAction::Alert, both, configured),
        Err(SignerError::SenderCount {
            expected: 2,
            actual: 1
        })
    );
    assert_eq!(
        check(
            PolicyAction::Alert,
            signers(vec![key(SHA, 1), key(SHA, 2)], vec![key(SHA, 1)]),
            configured
        ),
        Err(SignerError::GuardianCount {
            expected: 0,
            actual: 1
        })
    );
    assert_eq!(
        check(transfer(1), signers(vec![], vec![]), configured),
        Err(SignerError::SenderCount {
            expected: 1,
            actual: 0
        })
    );
    let change = PolicyAction::ChangePolicy(TripletIndex::new(0).unwrap());
    let alone = signers(vec![], vec![shared]);
    assert_eq!(
        check(change, alone.clone(), configured),
        Err(SignerError::GuardianCount {
            expected: 2,
            actual: 1
        })
    );
    assert_eq!(
        check(change, alone, Some((guardian, PolicyRef::Initial))),
        Ok(Delay::TwoWeeks)
    );
}

#[test]
fn test_guardian_must_match_the_named_account_and_use_its_selected_key() {
    let sender = Address::from([8; 32]);
    let guardian = Address::from([7; 32]);
    let owner_policy = policy(guardian, None);
    let guardian_policy = policy([6; 32].into(), Some(1));
    let check = |sender_address, supplied_guardian, signer, unsafe_schemes: &[SignatureScheme]| {
        signers(vec![], vec![signer]).authorize(
            PolicyAction::ChangePolicy(TripletIndex::new(0).unwrap()),
            (sender_address, PolicyRef::Stored(&owner_policy)),
            || Some((supplied_guardian, PolicyRef::Stored(&guardian_policy))),
            SchemeSet::new(&[SHA, BLAKE]).unwrap(),
            unsafe_schemes,
        )
    };
    assert_eq!(
        check(sender, guardian, key(SHA, 1), &[]),
        Ok(Delay::TwoWeeks)
    );
    assert_eq!(
        check(sender, [9; 32].into(), key(SHA, 1), &[]),
        Err(SignerError::WrongGuardian)
    );
    assert_eq!(
        check(guardian, guardian, key(SHA, 1), &[]),
        Err(SignerError::WrongGuardian)
    );
    assert_eq!(
        check(sender, guardian, key(SHA, 4), &[]),
        Err(SignerError::UnauthorizedKey(SignaturePosition::Guardian(0)))
    );
    assert_eq!(
        check(sender, guardian, key(BLAKE, 1), &[]),
        Err(SignerError::WrongScheme(SignaturePosition::Guardian(0)))
    );
    assert_eq!(
        check(sender, guardian, key(SHA, 1), &[SHA]),
        Err(SignerError::WrongScheme(SignaturePosition::Guardian(0)))
    );
    assert_eq!(
        check(sender, guardian, key(BLAKE, 1), &[SHA]),
        Ok(Delay::TwoWeeks)
    );
}

fn key(scheme: SignatureScheme, byte: u8) -> PublicKey {
    PublicKey::new(scheme, &[byte; 32]).unwrap()
}

fn list<T, const MAX: u16>(values: Vec<T>) -> BoundedVec<T, MAX> {
    BoundedVec::new(values).unwrap()
}

fn signers(sender: Vec<PublicKey>, guardian: Vec<PublicKey>) -> RoleLists<PublicKey> {
    RoleLists::new(list(sender), list(guardian)).unwrap()
}

fn transfer(index: u8) -> PolicyAction {
    PolicyAction::Transfer(TripletIndex::new(index).unwrap())
}

fn policy(guardian: Address, guardian_threshold: Option<u8>) -> AccountPolicy {
    AccountPolicy::new(
        list(vec![
            LogicalKey::new(key(SHA, 1), Some(key(BLAKE, 1))).unwrap(),
            LogicalKey::new(key(SHA, 2), None).unwrap(),
            LogicalKey::new(key(SHA, 3), None).unwrap(),
        ]),
        list(vec![
            Triplet::new(false, 2, Delay::OneDay).unwrap(),
            Triplet::new(true, 1, Delay::Zero).unwrap(),
        ]),
        list(vec![Triplet::new(true, 0, Delay::TwoWeeks).unwrap()]),
        Some(guardian),
        list(vec![]),
        guardian_threshold,
        Some(2),
    )
    .unwrap()
}
