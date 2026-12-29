use super::{SignerView, TransactionView, TransferView, policy_view, view_transaction};
use crate::action::{ActionKindRequest, ActionRequest, SigningMode, TransferLine, tx_body};
use crate::hex_bytes::to_hex;
use crate::wallet_account::WalletAccount;
use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{
    Action, ChainId, Delay, Encode, Metadata, RoleLists, SignatureScheme, SigningKey, TripletIndex,
    TxBody, decode_exact,
};

const NETWORK: ChainId = ChainId::from_static("DEV_45");
const SCHEME: SignatureScheme = SignatureScheme::SlhDsaSha2_128s;

fn account() -> WalletAccount {
    let key = SigningKey::from_seed(SCHEME, &[3; 48]).expect("48 bytes is SLH-DSA's seed");
    WalletAccount::new(key)
}

fn request(nonce: u64) -> ActionRequest {
    ActionRequest {
        chain_id: ChainId::from_static("DEV_45"),
        nonce,
        price: "3".to_owned(),
        signing_mode: SigningMode::Owner,
        sender: None,
        metadata: None,
        action: ActionKindRequest::Transfers {
            triplet_index: 0,
            transfers: vec![TransferLine {
                recipient: to_hex(&[5; 32]),
                amount: "1200000".to_owned(),
            }],
            allow_zero_amounts: false,
            allow_self_transfer: false,
        },
    }
}

fn payment_body(nonce: u64) -> TxBody {
    tx_body(account().address(), &request(nonce)).unwrap()
}

/// A signed payment of [`account`] at `nonce`: its raw bytes and its hash.
fn signed_payment(nonce: u64) -> (Vec<u8>, String) {
    signed_body(payment_body(nonce), account().signing_key())
}

/// `body` signed by `key` alone, as the owner: its raw bytes and its hash.
fn signed_body(body: TxBody, key: &SigningKey) -> (Vec<u8>, String) {
    let owner = key.authorize_tx(&body.tx_hash(NETWORK));
    let hash = to_hex(body.tx_hash(NETWORK).as_bytes());
    let raw = Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
    .encode();
    (raw, hash)
}

fn owner_view() -> SignerView {
    let public_key = account().signing_key().public_key().clone();
    SignerView {
        scheme: "SLH-DSA-SHA2-128s",
        public_key: to_hex(public_key.as_bytes()),
        key_hash: to_hex(public_key.key_hash().as_bytes()),
        signature_bytes: SCHEME.signature_bytes(),
    }
}

/// The view of a payment of [`account`] at nonce 7.
fn later_payment_view(raw: &[u8], hash: String) -> TransactionView {
    TransactionView {
        hash,
        version: 1,
        sender: to_hex(account().address().as_bytes()),
        nonce: 7,
        price: "3".to_owned(),
        triplet_index: Some(0),
        token_id: Some(0),
        action: "transfer",
        transfers: vec![TransferView {
            recipient: to_hex(&[5; 32]),
            amount: "1200000".to_owned(),
        }],
        stop_actions: None,
        proposed_policy: None,
        alert_level: None,
        metadata: None,
        sender_signers: vec![owner_view()],
        guardian_signers: vec![],
        signatures_verify: true,
        body_bytes: raw.len() - account_authorization_bytes(raw),
        transaction_bytes: raw.len(),
    }
}

fn account_authorization_bytes(raw: &[u8]) -> usize {
    decode_exact::<Transaction>(raw)
        .unwrap()
        .authorization
        .encode()
        .len()
}

#[test]
fn test_shows_every_field_of_a_signed_payment() {
    let (raw, hash) = signed_payment(7);
    let view = view_transaction(&raw, NETWORK).unwrap();
    assert_eq!(view, later_payment_view(&raw, hash));
    assert_eq!(view.body_bytes, payment_body(7).encoded_len());
}

#[test]
fn test_shows_the_metadata_of_a_body_that_carries_some() {
    let metadata_bytes: [u8; 32] =
        core::array::from_fn(|index| 0x40 + u8::try_from(index).unwrap());
    let (raw, hash) = signed_body(
        TxBody {
            metadata: Some(Metadata(metadata_bytes)),
            ..payment_body(7)
        },
        account().signing_key(),
    );
    let view = view_transaction(&raw, NETWORK).unwrap();
    assert_eq!(
        view,
        TransactionView {
            metadata: Some(
                "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f".to_owned()
            ),
            body_bytes: raw.len() - account_authorization_bytes(&raw),
            ..later_payment_view(&raw, hash)
        }
    );
    // 32 more bytes than the same payment with none.
    assert_eq!(view.body_bytes, payment_body(7).encoded_len() + 32);
    // 32 zero bytes are shown as metadata, not as none.
    let (raw, _) = signed_body(
        TxBody {
            metadata: Some(Metadata([0; 32])),
            ..payment_body(7)
        },
        account().signing_key(),
    );
    assert_eq!(
        view_transaction(&raw, NETWORK).unwrap().metadata,
        Some(format!("0x{}", "00".repeat(32)))
    );
}

#[test]
fn test_names_an_alert_and_its_level() {
    let (raw, _) = signed_body(
        TxBody {
            action: Action::Alert {
                level: Delay::TwoHours,
            },
            ..payment_body(7)
        },
        account().signing_key(),
    );
    let result = view_transaction(&raw, NETWORK).unwrap();
    assert_eq!(result.action, "alert");
    assert_eq!(result.token_id, None);
    assert_eq!(result.alert_level, Some(3));
    assert_eq!(result.triplet_index, None);
    assert_eq!(result.stop_actions, None);
    assert_eq!(result.proposed_policy, None);
    assert!(result.transfers.is_empty());
}

#[test]
fn test_displays_a_policy_change_in_full() {
    let policy = WalletAccount::funded(NETWORK, 5).policy().clone();
    for stop_actions in [true, false] {
        let (raw, _) = signed_body(
            TxBody {
                action: Action::ChangePolicy {
                    triplet_index: TripletIndex::new(1).unwrap(),
                    stop_actions,
                    proposed_policy: policy.clone(),
                },
                ..payment_body(7)
            },
            account().signing_key(),
        );
        let result = view_transaction(&raw, NETWORK).unwrap();
        assert_eq!(result.action, "change_policy");
        assert_eq!(result.token_id, None);
        assert_eq!(result.triplet_index, Some(1));
        assert_eq!(result.stop_actions, Some(stop_actions));
        assert_eq!(result.proposed_policy, Some(policy_view(&policy)));
        assert_eq!(result.alert_level, None);
        assert!(result.transfers.is_empty());
    }
}

#[test]
fn test_says_a_tampered_signature_does_not_verify() {
    let (mut raw, hash) = signed_payment(7);
    // The last byte ends the owner's signature.
    let last_of_signature = raw.len() - 2;
    raw[last_of_signature] ^= 0x01;
    assert_eq!(
        view_transaction(&raw, NETWORK).unwrap(),
        TransactionView {
            signatures_verify: false,
            ..later_payment_view(&raw, hash)
        }
    );
}

#[test]
fn test_signature_verification_leaves_key_membership_to_state() {
    let other_key = SigningKey::from_seed(SCHEME, &[4; 48]).expect("48 bytes is SLH-DSA's seed");
    let (raw, _) = signed_body(payment_body(0), &other_key);
    let view = view_transaction(&raw, NETWORK).unwrap();
    assert!(view.signatures_verify);
    assert_ne!(view.sender, to_hex(other_key.address().as_bytes()));
    assert_eq!(
        view.sender_signers
            .first()
            .expect("a payment is signed by its owner")
            .public_key,
        to_hex(other_key.public_key().as_bytes())
    );
}

#[test]
fn test_import_reports_the_duplicate_guardian_position() {
    let body = payment_body(7);
    let approval = account().signing_key().authorize_tx(&body.tx_hash(NETWORK));
    let raw = [
        body.encode(),
        vec![0, 2],
        approval.encode(),
        approval.encode(),
    ]
    .concat();
    assert_eq!(
        view_transaction(&raw, NETWORK).unwrap_err().to_string(),
        "duplicate signer at guardian signature 1 for transfer with triplet 0"
    );
}

#[test]
fn test_refuses_bytes_that_are_not_one_transaction() {
    let (raw, _) = signed_payment(7);
    assert!(view_transaction(&raw[..raw.len() - 1], NETWORK).is_err());
    let mut longer = raw.clone();
    longer.push(0);
    assert!(view_transaction(&longer, NETWORK).is_err());
    assert!(view_transaction(&[], NETWORK).is_err());
    // A version the format does not have, where the body starts.
    let mut unknown_version = raw;
    unknown_version[0] = 3;
    assert!(view_transaction(&unknown_version, NETWORK).is_err());
}

#[test]
fn test_another_network_changes_the_hash_and_invalidates_the_signature() {
    let (raw, hash) = signed_payment(7);
    let view = view_transaction(&raw, ChainId::from_static("DEV_46")).unwrap();
    assert_ne!(view.hash, hash);
    assert!(!view.signatures_verify);
}
