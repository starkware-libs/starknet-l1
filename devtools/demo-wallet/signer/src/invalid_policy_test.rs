use starknet_pq_ledger_core::{
    AccountPolicy, Address, ChainId, DecodeError, Digest, Encode, MAX_LOGICAL_KEYS, MAX_TRIPLETS,
    MAX_WATCHERS, PublicKey, SignatureScheme, Transaction, decode_exact,
};

use super::{draft_bytes, invalid_policy_bytes};
use crate::{
    ActionError, ActionKindRequest, ActionRequest, PolicyFieldError, PolicyView, SigningMode,
    policy_view, to_hex, tx_body, unsigned_transaction,
};

fn draft() -> PolicyView {
    let slot = PublicKey::new(SignatureScheme::SlhBlake2s128s, &[1; 32]).unwrap();
    let mut policy = policy_view(&AccountPolicy::single_key(slot));
    policy.guardian = Some(to_hex(&[2; 32]));
    policy.watchers = vec![to_hex(&[3; 32])];
    policy.threshold_as_watcher = Some(1);
    policy.delayed_fee_cap = "7".to_owned();
    policy
}

fn request(proposed_policy: PolicyView) -> ActionRequest {
    request_of(true, proposed_policy)
}

fn request_of(stop_actions: bool, proposed_policy: PolicyView) -> ActionRequest {
    ActionRequest {
        chain_id: ChainId::DEVNET,
        sender: Some(to_hex(&[4; 32])),
        nonce: 42,
        price: "123".into(),
        signing_mode: SigningMode::Owner,
        metadata: None,
        action: ActionKindRequest::ChangePolicy {
            triplet_index: 1,
            stop_actions,
            proposed_policy,
        },
    }
}

#[test]
fn test_matches_the_ledger_encoding_but_never_returns_a_valid_change() {
    let mut policy = draft();
    let mut backup = policy.keys[0].slots[0].clone();
    backup.scheme_type = SignatureScheme::SlhDsaSha2_128f.tag();
    policy.keys[0].slots.push(backup);
    for stop_actions in [true, false] {
        let request = request_of(stop_actions, policy.clone());
        let body = tx_body(Address(Digest([0; 32])), &request).unwrap();
        assert_eq!(
            draft_bytes(&request).unwrap(),
            unsigned_transaction(body).encode()
        );
        assert_eq!(
            invalid_policy_bytes(&request),
            Err(ActionError::NotInvalidPolicy)
        );
    }
}

#[test]
fn test_rejects_other_actions_missing_sender_and_metadata_before_encoding() {
    let mut other = request(draft());
    other.action = ActionKindRequest::Alert { level: 3 };
    assert_eq!(draft_bytes(&other), Err(ActionError::NotInvalidPolicy));

    let mut missing = request(draft());
    missing.sender = None;
    assert_eq!(draft_bytes(&missing), Err(ActionError::NotInvalidPolicy));

    let mut metadata = request(draft());
    metadata.metadata = Some(to_hex(&[5; 32]));
    assert_eq!(draft_bytes(&metadata), Err(ActionError::NotInvalidPolicy));
}

#[test]
fn test_empty_rules_and_zero_owners_reach_the_policy_decoder() {
    let mut policy = draft();
    policy.transfer_triplets.clear();
    let (raw, code) = invalid_policy_bytes(&request(policy)).unwrap();
    assert_eq!(code, "INVALID_ACCOUNT_POLICY");
    assert_eq!(
        decode_exact::<Transaction>(&raw),
        Err(DecodeError::Invalid {
            type_name: "AccountPolicy",
            reason: "each action needs a triplet",
        })
    );
    let mut policy = draft();
    policy.change_policy_triplets[0].owner_threshold = 0;
    let (raw, code) = invalid_policy_bytes(&request(policy)).unwrap();
    assert_eq!(code, "INVALID_ACCOUNT_POLICY");
    assert_eq!(
        decode_exact::<Transaction>(&raw),
        Err(DecodeError::Invalid {
            type_name: "Triplet",
            reason: "a triplet must require at least one signer",
        })
    );
}

#[test]
fn test_unknown_delays_are_rejected() {
    let mut policy = draft();
    policy.transfer_triplets[0].delay_level = 255;
    assert_eq!(
        invalid_policy_bytes(&request(policy)),
        Err(ActionError::NotInvalidPolicy)
    );
}

fn assert_over_cap(policy: PolicyView, type_name: &'static str, cap: u16) {
    let (raw, code) = invalid_policy_bytes(&request(policy)).unwrap();
    assert_eq!(code, "MALFORMED_TRANSACTION");
    assert_eq!(
        decode_exact::<Transaction>(&raw),
        Err(DecodeError::LengthOverCap {
            type_name,
            len: u64::from(cap) + 1,
            cap: usize::from(cap),
        })
    );
}

#[test]
fn test_each_policy_list_can_exceed_its_cap_by_one() {
    let mut policy = draft();
    policy.keys = vec![policy.keys[0].clone(); usize::from(MAX_LOGICAL_KEYS) + 1];
    assert_over_cap(policy, "AccountPolicy.keys", MAX_LOGICAL_KEYS);

    let mut policy = draft();
    policy.transfer_triplets =
        vec![policy.transfer_triplets[0].clone(); usize::from(MAX_TRIPLETS) + 1];
    assert_over_cap(policy, "AccountPolicy.transfer_triplets", MAX_TRIPLETS);

    let mut policy = draft();
    policy.change_policy_triplets =
        vec![policy.change_policy_triplets[0].clone(); usize::from(MAX_TRIPLETS) + 1];
    assert_over_cap(policy, "AccountPolicy.change_policy_triplets", MAX_TRIPLETS);

    let mut policy = draft();
    policy.watchers = vec![policy.watchers[0].clone(); usize::from(MAX_WATCHERS) + 1];
    assert_over_cap(policy, "AccountPolicy.watchers", MAX_WATCHERS);
}

#[test]
fn test_two_extra_rules_are_rejected_before_encoding() {
    let mut policy = draft();
    policy.transfer_triplets =
        vec![policy.transfer_triplets[0].clone(); usize::from(MAX_TRIPLETS) + 2];
    assert_eq!(
        invalid_policy_bytes(&request(policy)),
        Err(ActionError::Policy(PolicyFieldError::TooMany("triplets")))
    );
}
