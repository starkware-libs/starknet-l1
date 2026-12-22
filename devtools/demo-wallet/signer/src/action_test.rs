use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Address, Amount, BoundedVec, Delay, Digest, Encode, GasPrice,
    LogicalKey, MAX_GUARDIAN_SIGNATURES, MAX_LOGICAL_KEYS, Metadata, NetworkId, Nonce,
    OverCapError, PolicyAction, PolicyRef, PublicKey, RoleListError, RoleLists, SchemeSet,
    SignaturePosition, SignatureScheme, SigningKey, TransactionVersion, Transfer, Transfers,
    Triplet, TripletIndex, TxBody, TxBodyError, decode_exact,
};

use super::{
    ActionError, ActionKindRequest, ActionRequest, PreviewContext, SignedAction, SignerRole,
    SigningMode, TransferLine, add_signature, encode_action, preview_action, tx_body,
    unsigned_transaction,
};
use crate::decimal_amount::AmountError;
use crate::hex_bytes::{HexError, from_hex, to_hex};
use crate::transaction_view::{KeyView, policy_view};
use crate::wallet_account::WalletAccount;

const NETWORK: u64 = 45;
const LATER_NONCE: u64 = 7;

fn address(byte: u8) -> Address {
    Address(Digest([byte; 32]))
}

fn address_hex(byte: u8) -> String {
    to_hex(&[byte; 32])
}

fn schemes() -> SchemeSet {
    SchemeSet::new(&SignatureScheme::ALL).unwrap()
}

fn check_signatures(
    transaction: &Transaction,
    owner: Option<&SigningKey>,
    guardian: Option<&SigningKey>,
) {
    assert_eq!(
        transaction
            .authorization
            .verify_signatures(&transaction.tx_hash(NetworkId(NETWORK)), schemes()),
        Ok(())
    );
    let public_key = |key: &SigningKey| key.public_key().clone();
    assert_eq!(
        transaction.authorization.signers(),
        RoleLists::from_single_signers(owner.map(public_key), guardian.map(public_key))
    );
}

fn sender() -> Address {
    address(1)
}

/// A payment the owner signs alone, from the signing key's own account.
fn request(nonce: u64, transfers: &[(u8, &str)]) -> ActionRequest {
    ActionRequest {
        network: NETWORK,
        nonce,
        price: "2".to_owned(),
        signing_mode: SigningMode::Owner,
        sender: None,
        metadata: None,
        action: ActionKindRequest::Transfers {
            triplet_index: 0,
            transfers: transfers
                .iter()
                .map(|(recipient, amount)| TransferLine {
                    recipient: address_hex(*recipient),
                    amount: (*amount).to_owned(),
                })
                .collect(),
            allow_zero_amounts: false,
            allow_self_transfer: false,
        },
    }
}

fn body(nonce: u64, transfers: &[(u8, &str)]) -> TxBody {
    tx_body(sender(), &request(nonce, transfers)).unwrap()
}

fn preview_keys(count: u8) -> Vec<KeyView> {
    (1..=count)
        .map(|index| KeyView {
            scheme_type: SignatureScheme::SlhBlake2s128s.tag(),
            public_key: address_hex(index),
        })
        .collect()
}

/// The sender uses its initial policy and the recipients `new_recipients` have no record.
fn context(new_recipients: &[Address], balance: u128) -> PreviewContext {
    PreviewContext {
        policy: None,
        owner_keys: preview_keys(1),
        guardian_keys: preview_keys(1),
        num_watchers: 0,
        new_recipients: new_recipients
            .iter()
            .map(|recipient| to_hex(recipient.as_bytes()))
            .collect(),
        waits: Some(false),
        balance: balance.to_string(),
        num_owner_signatures: 1,
        num_guardian_signatures: 1,
    }
}

fn preview_transfer(
    own_address: Address,
    body: &TxBody,
    new_recipients: &[Address],
    balance: u128,
) -> Result<super::ActionPreview, ActionError> {
    preview_action(
        own_address,
        body,
        SigningMode::Owner,
        &context(new_recipients, balance),
    )
}

/// `body` signed by `signing_key` alone, as the owner.
fn sign_transfer(signing_key: &SigningKey, body: TxBody) -> SignedAction {
    let signed = signed_by(unsigned_transaction(body), SignerRole::Owner, [signing_key]);
    encode_action(&signed, NetworkId(NETWORK))
}

/// `transaction` with the signature of each of `keys` added to the list of `role`, in turn.
fn signed_by<'a>(
    transaction: Transaction,
    role: SignerRole,
    keys: impl IntoIterator<Item = &'a SigningKey>,
) -> Transaction {
    keys.into_iter().fold(transaction, |partial, key| {
        add_signature(partial, NetworkId(NETWORK), role, key).unwrap()
    })
}

/// The public keys of `keys`, in the ledger's order.
fn sorted<const MAX: u16>(keys: &[SigningKey]) -> BoundedVec<PublicKey, MAX> {
    let mut public_keys: Vec<_> = keys.iter().map(|key| key.public_key().clone()).collect();
    public_keys.sort();
    BoundedVec::new(public_keys).unwrap()
}

/// A key of SLH-DSA-SHA2-128f, which signs fastest of the schemes, from a seed of `byte`.
fn fast_key(byte: u8) -> SigningKey {
    let scheme = SignatureScheme::SlhDsaSha2_128f;
    SigningKey::from_seed(scheme, &vec![byte; scheme.seed_bytes()]).unwrap()
}

fn slh_sha2_account() -> WalletAccount {
    let key = SigningKey::from_seed(SignatureScheme::SlhDsaSha2_128s, &[7; 48])
        .expect("48 bytes is SLH-DSA's seed");
    WalletAccount::new(key)
}

fn transfers(lines: &[(u8, u128)]) -> Transfers {
    let lines = lines
        .iter()
        .map(|&(recipient, amount)| Transfer {
            recipient: address(recipient),
            amount: Amount(amount),
        })
        .collect();
    Transfers::new(lines).expect("at most 16 transfers")
}

#[test]
fn test_builds_the_action_the_request_names() {
    assert_eq!(
        body(LATER_NONCE, &[(2, "250000"), (3, "5")]),
        TxBody {
            version: TransactionVersion::V1,
            sender: sender(),
            nonce: Nonce(LATER_NONCE),
            price: GasPrice(2),
            action: Action::Transfer {
                triplet_index: TripletIndex::new(0).unwrap(),
                transfers: transfers(&[(2, 250_000), (3, 5)])
            },
            metadata: None,
        }
    );
}

#[test]
fn test_uses_the_same_sender_at_every_nonce() {
    let first = body(0, &[(2, "1")]);
    assert_eq!(first.sender, sender());
    assert_eq!(first.check(schemes()), Ok(()));
    for nonce in [1, LATER_NONCE, u64::MAX] {
        let later = body(nonce, &[(2, "1")]);
        assert_eq!(later.sender, sender());
        assert_eq!(later.check(schemes()), Ok(()), "nonce {nonce}");
    }
}

#[test]
fn test_transfer_list_limits_and_recipient_rules() {
    let body_of = |transfers: &[(u8, &str)]| tx_body(sender(), &request(1, transfers));
    assert_eq!(body_of(&[]).map(|body| body.encoded_len()), Ok(61));
    assert_eq!(
        body_of(&[(2, "10"), (3, "0")]),
        Err(ActionError::ZeroAmount { index: 1 })
    );
    assert_eq!(
        body_of(&[(1, "1")]),
        Err(ActionError::Recipients(TxBodyError::SelfTransfer))
    );
    assert_eq!(
        body_of(&[(3, "2"), (2, "1")]),
        Err(ActionError::Recipients(TxBodyError::InvalidRecipientOrder))
    );
    assert_eq!(
        body_of(&[(2, "1"), (2, "2")]),
        Err(ActionError::Recipients(TxBodyError::DuplicateRecipient))
    );
    let seventeen: Vec<(u8, &str)> = (0..17).map(|index| (index, "1")).collect();
    assert_eq!(
        body_of(&seventeen),
        Err(ActionError::TooManyTransfers { num_transfers: 17 })
    );
    let sixteen: Vec<(u8, &str)> = (2..18).map(|index| (index, "1")).collect();
    assert_eq!(
        body_of(&sixteen).map(|body| body.encoded_len()),
        Ok(59 + 1 + 16 * 48 + 1)
    );
    let max = u128::MAX.to_string();
    assert_eq!(body_of(&[(2, &max), (3, "1")]), Err(ActionError::Overflow));
}

#[test]
fn test_names_the_field_that_is_malformed() {
    let mut bad_price = request(1, &[(2, "1")]);
    bad_price.price = "1.5".to_owned();
    assert_eq!(
        tx_body(sender(), &bad_price),
        Err(ActionError::Amount {
            field: "price".to_owned(),
            error: AmountError::NotADigit { position: 1 }
        })
    );
    let mut bad_recipient = request(1, &[(2, "1")]);
    let ActionKindRequest::Transfers { transfers, .. } = &mut bad_recipient.action else {
        panic!("a payment's action is transfers");
    };
    transfers[0].recipient = "0x12".to_owned();
    assert_eq!(
        tx_body(sender(), &bad_recipient),
        Err(ActionError::Recipient {
            index: 0,
            error: HexError::WrongLength {
                expected: 32,
                found: 1
            }
        })
    );
    assert_eq!(
        tx_body(sender(), &request(1, &[(2, "-5")])),
        Err(ActionError::Amount {
            field: "amount of transfer 0".to_owned(),
            error: AmountError::NotADigit { position: 0 }
        })
    );
}

/// Metadata whose 32 bytes all differ, as the page writes it.
const METADATA_HEX: &str = "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";

#[test]
fn test_a_request_carries_the_metadata_it_names_and_none_otherwise() {
    // No metadata unless the request names some.
    let without = request(LATER_NONCE, &[(2, "250000")]);
    assert_eq!(tx_body(sender(), &without).unwrap().metadata, None);
    // The 32 bytes the request names, in the order it writes them.
    let with = ActionRequest {
        metadata: Some(METADATA_HEX.to_owned()),
        ..without.clone()
    };
    let body = tx_body(sender(), &with).unwrap();
    assert_eq!(
        body.metadata,
        Some(Metadata(core::array::from_fn(|index| {
            0x40 + u8::try_from(index).unwrap()
        })))
    );
    assert_eq!(
        body,
        TxBody {
            metadata: body.metadata,
            ..tx_body(sender(), &without).unwrap()
        }
    );
    // 64 zeros are metadata, not none.
    let zeros = ActionRequest {
        metadata: Some(format!("0x{}", "00".repeat(32))),
        ..without.clone()
    };
    assert_eq!(
        tx_body(sender(), &zeros).unwrap().metadata,
        Some(Metadata([0; 32]))
    );
    // The page sends it as the field `metadata`, and may leave it out.
    let json = format!(
        r#"{{"network":45,"nonce":7,"price":"2","signingMode":"owner","action":{{"kind":"transfers","tripletIndex":0,"transfers":[{{"recipient":"{}","amount":"250000"}}]}},"metadata":"{METADATA_HEX}"}}"#,
        address_hex(2)
    );
    assert_eq!(serde_json::from_str::<ActionRequest>(&json).unwrap(), with);

    // It costs the gas of its 32 bytes, at 16 a byte, and nothing else.
    let preview = preview_transfer(sender(), &body, &[], 1_000_000).unwrap();
    assert_eq!(preview.body_bytes, 141);
    assert_eq!(preview.gas, 48_384 + 143 * 16 + 1_500 + 1_000);
    assert_eq!(preview.gas, 53_172);
    assert_eq!(preview.max_gas, 53_172 + 1_000_000 + 85_000 + 48_000);
    assert_eq!(preview.total_amount, "250000");
    assert_eq!(preview.estimated_fee, "106344");

    // It is signed with the rest of the body, and the node reads it back.
    let account = slh_sha2_account();
    let body = tx_body(account.address(), &with).unwrap();
    let signed = sign_transfer(account.signing_key(), body.clone());
    assert_eq!(
        signed.hash,
        to_hex(body.tx_hash(NetworkId(NETWORK)).as_bytes())
    );
    assert_eq!(signed.body_bytes, 141);
    let transaction = decoded(&signed.raw);
    assert_eq!(transaction.body, body);
    check_signatures(&transaction, Some(account.signing_key()), None);
}

#[test]
fn test_refuses_metadata_that_is_not_32_bytes_of_hex() {
    let with = |metadata: &str| {
        tx_body(
            sender(),
            &ActionRequest {
                metadata: Some(metadata.to_owned()),
                ..request(LATER_NONCE, &[(2, "250000")])
            },
        )
    };
    assert_eq!(with(METADATA_HEX).map(|body| body.encoded_len()), Ok(141));
    // 31 bytes and 33: the largest below and the first above.
    assert_eq!(
        with(&METADATA_HEX[..64]),
        Err(ActionError::Metadata(HexError::WrongLength {
            expected: 32,
            found: 31
        }))
    );
    assert_eq!(
        with(&format!("{METADATA_HEX}60")),
        Err(ActionError::Metadata(HexError::TooLong { max_bytes: 32 }))
    );
    // No bytes at all are not "no metadata": a request with none leaves the field out.
    assert_eq!(
        with("0x"),
        Err(ActionError::Metadata(HexError::WrongLength {
            expected: 32,
            found: 0
        }))
    );
    assert_eq!(
        with(&METADATA_HEX[2..]),
        Err(ActionError::Metadata(HexError::MissingPrefix))
    );
    assert_eq!(
        with(&METADATA_HEX.replace("4f", "4g")),
        Err(ActionError::Metadata(HexError::NotHex { position: 31 }))
    );
    assert_eq!(
        ActionError::Metadata(HexError::MissingPrefix).to_string(),
        "metadata: the hex does not start with 0x"
    );
}

#[test]
fn test_reads_the_request_the_page_sends_and_no_other_field() {
    let json = format!(
        r#"{{"network":45,"nonce":7,"price":"2","signingMode":"owner","action":{{"kind":"transfers","tripletIndex":0,"transfers":[{{"recipient":"{}","amount":"250000"}}]}}}}"#,
        address_hex(2)
    );
    assert_eq!(
        serde_json::from_str::<ActionRequest>(&json).unwrap(),
        request(LATER_NONCE, &[(2, "250000")])
    );
    // A request without the network names no transaction: the network is part of what is signed.
    let without_network = json.replace(r#""network":45,"#, "");
    assert!(
        serde_json::from_str::<ActionRequest>(&without_network)
            .unwrap_err()
            .to_string()
            .contains("missing field `network`")
    );
    let with_extra = json.replace(r#""nonce":7"#, r#""nonce":7,"from":"0x00""#);
    assert!(
        serde_json::from_str::<ActionRequest>(&with_extra)
            .unwrap_err()
            .to_string()
            .contains("unknown field `from`")
    );
    let unknown_kind = json.replace(r#""kind":"transfers""#, r#""kind":"swap""#);
    assert!(
        serde_json::from_str::<ActionRequest>(&unknown_kind)
            .unwrap_err()
            .to_string()
            .contains("unknown variant `swap`")
    );
    let unknown_set = json.replace(r#""signingMode":"owner""#, r#""signingMode":"custodian""#);
    assert!(
        serde_json::from_str::<ActionRequest>(&unknown_set)
            .unwrap_err()
            .to_string()
            .contains("unknown variant `custodian`")
    );
}

#[test]
fn test_prices_a_later_payment_as_the_node_does() {
    // One BLAKE2s-128s key, two role counts, a sender update, policy read and credit.
    let body = body(LATER_NONCE, &[(2, "250000")]);
    let preview = preview_transfer(sender(), &body, &[], 1_000_000).unwrap();
    assert_eq!(preview.body_bytes, 109);
    assert_eq!(preview.gas, 48_384 + 111 * 16 + 1_500 + 1_000);
    assert_eq!(preview.gas, 52_660);
    assert_eq!(preview.max_gas, 52_660 + 1_000_000 + 85_000 + 48_000);
    assert_eq!(preview.total_amount, "250000");
    assert_eq!(preview.estimated_fee, "105320");
    assert_eq!(preview.balance_after.as_deref(), Some("644680"));

    let creating = preview_transfer(sender(), &body, &[address(2)], 1_000_000).unwrap();
    assert_eq!(preview.max_fee, "2371320");
    assert_eq!(creating.gas, 1_052_660);
    assert_eq!(creating.new_account_gas, 1_000_000);
    assert_eq!(creating.max_gas, 1_185_660);
    assert_eq!(creating.estimated_fee, "2105320");
}

#[test]
fn test_prices_the_first_payment_at_the_regular_rate() {
    let body = body(0, &[(2, "250000")]);
    let preview = preview_transfer(sender(), &body, &[], 1_000_000).unwrap();
    assert_eq!(preview.body_bytes, 109);
    assert_eq!(preview.gas, 52_660);
    assert_eq!(preview.max_gas, 52_660 + 1_000_000 + 85_000 + 48_000);
    assert_eq!(preview.estimated_fee, "105320");
    assert_eq!(preview.balance_after.as_deref(), Some("644680"));
}

#[test]
fn test_charges_a_new_record_once_per_distinct_recipient_the_payment_names() {
    let body = body(LATER_NONCE, &[(2, "1003"), (3, "20")]);
    let two_transfers = 52_660 + 48 * 16 + 1_000;
    let gas = |new_recipients: &[Address]| {
        preview_transfer(sender(), &body, new_recipients, 1_000_000)
            .unwrap()
            .gas
    };
    assert_eq!(gas(&[]), two_transfers);
    assert_eq!(gas(&[address(2)]), two_transfers + 1_000_000);
    assert_eq!(gas(&[address(3)]), two_transfers + 1_000_000);
    assert_eq!(gas(&[address(2), address(3)]), two_transfers + 2_000_000);
    // A new address the payment does not name, and one listed twice, change nothing.
    assert_eq!(gas(&[address(9)]), two_transfers);
    assert_eq!(gas(&[address(2), address(2)]), two_transfers + 1_000_000);
    let preview = preview_transfer(sender(), &body, &[], 1_000_000).unwrap();
    assert_eq!(preview.total_amount, "1023");
    // Two new records, and the row of a transfer that waits, which `starknet-pq-ledger-core`'s
    // bound counts whatever the account's delays.
    assert_eq!(
        preview.max_gas,
        two_transfers + 2_000_000 + 120_000 + 48_000
    );
}

#[test]
fn test_preview_checks_the_balance_at_the_estimated_fee() {
    let body = body(LATER_NONCE, &[(2, "250000")]);
    let short = preview_transfer(sender(), &body, &[], 355_319).unwrap();
    assert_eq!(short.balance_after, None);
    let exact = preview_transfer(sender(), &body, &[], 355_320).unwrap();
    assert_eq!(exact.balance_after.as_deref(), Some("0"));
}

#[test]
fn test_refuses_a_payment_whose_amount_and_fee_do_not_fit_a_u128() {
    // The amount and the estimated fee of 105,320 each fit. Their sum overflows.
    let amount = (u128::MAX - 100_000).to_string();
    let body = body(LATER_NONCE, &[(2, &amount)]);
    assert_eq!(
        preview_transfer(sender(), &body, &[], u128::MAX),
        Err(ActionError::Overflow)
    );
}

fn decoded(raw_hex: &str) -> Transaction {
    decode_exact(&from_hex(raw_hex).unwrap()).unwrap()
}

#[test]
fn test_signs_a_first_payment_the_node_decodes_and_verifies() {
    let account = slh_sha2_account();
    let body = tx_body(account.address(), &request(0, &[(2, "250000")])).unwrap();
    let signed = sign_transfer(account.signing_key(), body.clone());
    assert_eq!(
        signed.hash,
        to_hex(body.tx_hash(NetworkId(NETWORK)).as_bytes())
    );
    let raw = from_hex(&signed.raw).unwrap();
    assert_eq!(raw.len(), signed.transaction_bytes);
    assert_eq!(signed.body_bytes, 109);
    // The body, which starts with its version, both role counts and the
    // owner's authorization (the scheme's tag, the key and the signature).
    assert_eq!(raw[0], 1);
    let scheme = SignatureScheme::SlhDsaSha2_128s;
    assert_eq!(
        signed.transaction_bytes,
        109 + 2 + 1 + scheme.public_key_bytes() + scheme.signature_bytes()
    );
    let transaction = decoded(&signed.raw);
    assert_eq!(transaction.body, body);
    assert_eq!(transaction.sender(), account.address());
    assert_ne!(
        transaction.tx_hash(NetworkId(NETWORK + 1)),
        transaction.tx_hash(NetworkId(NETWORK))
    );
    assert_eq!(transaction.num_signatures(), 1);
    check_signatures(&transaction, Some(account.signing_key()), None);
    assert_eq!(
        account.policy().keys()[0].slots().next(),
        Some(account.signing_key().public_key())
    );
}

#[test]
fn test_signs_a_later_payment_with_the_key_the_account_s_policy_lists() {
    let account = slh_sha2_account();
    let body = tx_body(account.address(), &request(LATER_NONCE, &[(2, "250000")])).unwrap();
    let signed = sign_transfer(account.signing_key(), body.clone());
    assert_eq!(signed.body_bytes, 109);
    let transaction = decoded(&signed.raw);
    assert_eq!(transaction.body, body);
    check_signatures(&transaction, Some(account.signing_key()), None);
}

#[test]
fn test_signs_under_the_devnet_scheme() {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let key = SigningKey::from_seed(scheme, &[9; 48]).expect("48 bytes is SLH-BLAKE2s-128s's seed");
    let account = WalletAccount::new(key);
    let body = tx_body(account.address(), &request(0, &[(2, "1")])).unwrap();
    let signed = sign_transfer(account.signing_key(), body);
    let transaction = decoded(&signed.raw);
    check_signatures(&transaction, Some(account.signing_key()), None);
    let signature = transaction
        .sole_signature()
        .expect("signed by the owner alone");
    assert_eq!(signature.scheme(), scheme);
    assert_eq!(
        signature.signature().as_bytes().len(),
        scheme.signature_bytes()
    );
}

#[test]
fn test_signature_verification_returns_the_key_for_execution_to_check() {
    let account = slh_sha2_account();
    let other_key = SigningKey::from_seed(SignatureScheme::SlhDsaSha2_128s, &[8; 48])
        .expect("48 bytes is SLH-DSA's seed");
    let later = tx_body(account.address(), &request(LATER_NONCE, &[(2, "1")])).unwrap();
    let transaction = decoded(&sign_transfer(&other_key, later).raw);
    check_signatures(&transaction, Some(&other_key), None);
    assert_eq!(
        account.policy().keys()[0].slots().next(),
        Some(account.signing_key().public_key())
    );
}

#[test]
fn test_builds_a_zero_amount_only_when_the_request_allows_it() {
    let mut zero = request(LATER_NONCE, &[(2, "10"), (3, "0")]);
    assert_eq!(
        tx_body(sender(), &zero),
        Err(ActionError::ZeroAmount { index: 1 })
    );
    let ActionKindRequest::Transfers {
        allow_zero_amounts, ..
    } = &mut zero.action
    else {
        panic!("a payment's action is transfers");
    };
    *allow_zero_amounts = true;
    let body = tx_body(sender(), &zero).unwrap();
    let Action::Transfer { transfers, .. } = &body.action else {
        panic!("a payment's action is transfers");
    };
    assert_eq!(transfers.as_slice()[1].amount, Amount(0));
    // The node's Amount rule: such a body is never includable.
    assert_eq!(body.check(schemes()), Err(TxBodyError::ZeroTransferAmount));
}

#[test]
fn test_reads_allow_zero_amounts_from_json_and_takes_its_absence_as_false() {
    let base = r#"{"network":1,"nonce":1,"price":"2","signingMode":"owner","action":{"kind":"transfers","tripletIndex":0,"transfers":[{"recipient":"0x0101010101010101010101010101010101010101010101010101010101010101","amount":"0"}]"#;
    let allows = |json: &str| match serde_json::from_str::<ActionRequest>(json)
        .map(|request| request.action)
    {
        Ok(ActionKindRequest::Transfers {
            allow_zero_amounts, ..
        }) => Ok(allow_zero_amounts),
        Ok(other) => panic!("not transfers: {other:?}"),
        Err(error) => Err(error.to_string()),
    };
    assert_eq!(allows(&format!("{base}}}}}")), Ok(false));
    assert_eq!(
        allows(&format!(r#"{base},"allowZeroAmounts":true}}}}"#)),
        Ok(true)
    );
    assert!(allows(&format!(r#"{base},"allowZero":true}}}}"#)).is_err());
}

/// Both role counts are encoded even when the guardian list is empty.
#[test]
fn test_owner_signature_precedes_the_guardian_count() {
    let account = slh_sha2_account();
    let body = tx_body(account.address(), &request(LATER_NONCE, &[(2, "1")])).unwrap();
    let raw = from_hex(&sign_transfer(account.signing_key(), body.clone()).raw).unwrap();
    assert_eq!(raw[body.encoded_len()], 1);
    assert_eq!(raw.last(), Some(&0));
    let mut flipped = raw.clone();
    flipped[raw.len() - 2] ^= 1;
    let transaction: Transaction = decode_exact(&flipped).unwrap();
    assert_eq!(
        transaction
            .authorization
            .verify_signatures(&transaction.tx_hash(NetworkId(NETWORK)), schemes()),
        Err(RoleListError::InvalidSignature(SignaturePosition::Sender(
            0
        )))
    );
    let mut wrong_count = raw.clone();
    wrong_count[body.encoded_len()] = u8::MAX;
    assert!(decode_exact::<Transaction>(&wrong_count).is_err());
    assert!(decode_exact::<Transaction>(&raw[..raw.len() - 1]).is_err());
    let mut longer = raw;
    longer.push(0);
    assert!(decode_exact::<Transaction>(&longer).is_err());
}

fn later_request(signing_mode: SigningMode, action: ActionKindRequest) -> ActionRequest {
    ActionRequest {
        signing_mode,
        action,
        ..request(LATER_NONCE, &[(2, "1")])
    }
}

#[test]
fn test_counts_the_guardian_s_signature_beside_the_owner_s() {
    let body = body(LATER_NONCE, &[(2, "1")]);
    let gas_of = |mode| {
        preview_action(sender(), &body, mode, &context(&[], 1_000_000))
            .unwrap()
            .gas
    };
    assert_eq!(
        gas_of(SigningMode::Both),
        gas_of(SigningMode::Owner) + 48_384 + 500
    );
    assert_eq!(gas_of(SigningMode::Both), 101_544);
}

#[test]
fn test_prices_each_signature_the_context_counts_in_the_lists_the_mode_names() {
    let body = body(LATER_NONCE, &[(2, "1")]);
    let preview = |mode, num_owner_signatures, num_guardian_signatures| {
        let counted = PreviewContext {
            owner_keys: preview_keys(num_owner_signatures),
            guardian_keys: preview_keys(num_guardian_signatures),
            num_owner_signatures,
            num_guardian_signatures,
            ..context(&[], 1_000_000)
        };
        preview_action(sender(), &body, mode, &counted)
    };
    let gas =
        |mode, num_owners, num_guardians| preview(mode, num_owners, num_guardians).unwrap().gas;
    let max_gas =
        |mode, num_owners, num_guardians| preview(mode, num_owners, num_guardians).unwrap().max_gas;
    let one = gas(SigningMode::Owner, 1, 1);
    assert_eq!(gas(SigningMode::Both, 3, 2), one + 4 * 48_384 + 500);
    assert_eq!(gas(SigningMode::Guardian, 1, 6), one + 5 * 48_384 + 500);
    assert_eq!(
        max_gas(SigningMode::Both, 12, 6),
        max_gas(SigningMode::Owner, 1, 1) + 17 * 48_384 + 500 + 24_000
    );
    // A count of a list the mode leaves out is not read, whatever it is.
    assert_eq!(gas(SigningMode::Owner, 2, 0), one + 48_384);
    assert_eq!(gas(SigningMode::Owner, 2, 7), one + 48_384);
    assert_eq!(gas(SigningMode::Guardian, 0, 1), one + 500);
    assert_eq!(gas(SigningMode::Guardian, 13, 1), one + 500);
    // A list the mode names holds one key to its cap.
    assert_eq!(gas(SigningMode::Owner, 12, 1), one + 11 * 48_384);
    for (mode, num_owners, num_guardians, role, count) in [
        (SigningMode::Owner, 0, 1, SignerRole::Owner, 0),
        (SigningMode::Both, 13, 1, SignerRole::Owner, 13),
        (SigningMode::Both, 1, 0, SignerRole::Guardian, 0),
        (SigningMode::Guardian, 1, 7, SignerRole::Guardian, 7),
    ] {
        assert_eq!(
            preview(mode, num_owners, num_guardians),
            Err(ActionError::SignatureCount { role, count })
        );
    }
}

#[test]
fn test_preview_prices_the_actual_keys_and_distinct_watchers() {
    let body = body(LATER_NONCE, &[(2, "1"), (3, "2")]);
    let mut values = PreviewContext {
        num_owner_signatures: 3,
        owner_keys: preview_keys(3),
        num_watchers: 1,
        ..context(&[], 1_000_000)
    };
    let preview =
        |values: &PreviewContext| preview_action(sender(), &body, SigningMode::Owner, values);
    assert_eq!(preview(&values).unwrap().gas, 155_196);
    values.owner_keys[0].scheme_type = SignatureScheme::SlhDsaSha2_128s.tag();
    assert_eq!(preview(&values).unwrap().gas, 165_196);
    values.owner_keys[0] = values.owner_keys[1].clone();
    assert_eq!(
        preview(&values),
        Err(ActionError::Signers(RoleListError::DuplicateSigner(
            SignaturePosition::Sender(1)
        )))
    );
}

#[test]
fn test_preview_limits_watcher_reads_for_each_signing_mode() {
    let body = body(LATER_NONCE, &[(2, "1")]);
    for (mode, cap, gas) in [
        (SigningMode::Owner, 12, 100_660),
        (SigningMode::Both, 18, 173_544),
        (SigningMode::Guardian, 18, 125_160),
    ] {
        let preview = |num_watchers| {
            let values = PreviewContext {
                num_watchers,
                ..context(&[], 1_000_000)
            };
            preview_action(sender(), &body, mode, &values)
        };
        assert_eq!(preview(cap).unwrap().gas, gas);
        assert_eq!(
            preview(cap + 1),
            Err(ActionError::Reads(OverCapError { len: cap + 1, cap }))
        );
    }
}

#[test]
fn test_preview_needs_all_signing_keys_before_quoting_a_fee() {
    let body = body(LATER_NONCE, &[(2, "1")]);
    let preview =
        |values: &PreviewContext| preview_action(sender(), &body, SigningMode::Both, values);
    let known = context(&[], 1_000_000);
    // Two BLAKE2s-128s signatures, a queued credit to a new account and 18 reads.
    assert_eq!(preview(&known).unwrap().max_gas, 1_258_544);
    for role in [SignerRole::Owner, SignerRole::Guardian] {
        let mut pending = known.clone();
        match role {
            SignerRole::Owner => pending.owner_keys.clear(),
            SignerRole::Guardian => pending.guardian_keys.clear(),
        }
        assert_eq!(
            preview(&pending),
            Err(ActionError::MissingKeys { role, count: 1 })
        );
    }
}

#[test]
fn test_reads_the_signature_counts_of_the_context_and_counts_one_when_absent() {
    let read = |json: &str| serde_json::from_str::<PreviewContext>(json).unwrap();
    let absent = read(r#"{"balance":"2"}"#);
    assert_eq!(
        (absent.num_owner_signatures, absent.num_guardian_signatures),
        (1, 1)
    );
    let counted = read(r#"{"balance":"2","numOwnerSignatures":3,"numGuardianSignatures":2}"#);
    assert_eq!(
        (
            counted.num_owner_signatures,
            counted.num_guardian_signatures
        ),
        (3, 2)
    );
}

#[test]
fn test_adds_each_signature_where_the_ledger_orders_its_key_whatever_order_keys_sign_in() {
    let owner_keys = [fast_key(1), fast_key(2), fast_key(3)];
    let guardian_keys = [fast_key(4), fast_key(5)];
    let unsigned = unsigned_transaction(body(LATER_NONCE, &[(2, "1")]));
    let in_order = |order: [usize; 3]| {
        let owners = order.map(|index| &owner_keys[index]);
        let with_owners = signed_by(unsigned.clone(), SignerRole::Owner, owners);
        signed_by(
            with_owners,
            SignerRole::Guardian,
            [&guardian_keys[1], &guardian_keys[0]],
        )
    };
    let forward = in_order([0, 1, 2]);
    let backward = in_order([2, 1, 0]);
    let expected = RoleLists::new(sorted(&owner_keys), sorted(&guardian_keys)).unwrap();
    for transaction in [&forward, &backward] {
        assert_eq!(transaction.authorization.signers(), expected);
        assert_eq!(
            transaction
                .authorization
                .verify_signatures(&transaction.tx_hash(NetworkId(NETWORK)), schemes()),
            Ok(())
        );
        assert_eq!(transaction.body, unsigned.body);
        // What the node decodes is what was signed.
        assert_eq!(
            &decode_exact::<Transaction>(&transaction.encode()).unwrap(),
            transaction
        );
    }
}

#[test]
fn test_adds_the_owner_s_signatures_beside_those_an_approval_carries() {
    let guardian_keys = [fast_key(4), fast_key(5)];
    let owner_key = fast_key(1);
    let unsigned = unsigned_transaction(body(LATER_NONCE, &[(2, "1")]));
    let approval = signed_by(
        unsigned,
        SignerRole::Guardian,
        [&guardian_keys[0], &guardian_keys[1]],
    );
    let signed = signed_by(approval.clone(), SignerRole::Owner, [&owner_key]);
    assert_eq!(
        signed.authorization.guardian(),
        approval.authorization.guardian()
    );
    assert_eq!(
        signed.authorization.signers().sender(),
        [owner_key.public_key().clone()]
    );
}

#[test]
fn test_takes_every_signature_a_policy_can_ask_and_no_more() {
    let owner_keys: Vec<SigningKey> = (1..=12).map(fast_key).collect();
    let guardian_keys: Vec<SigningKey> = (21..=26).map(fast_key).collect();
    assert_eq!(owner_keys.len(), usize::from(MAX_LOGICAL_KEYS));
    assert_eq!(guardian_keys.len(), usize::from(MAX_GUARDIAN_SIGNATURES));
    let body = body(LATER_NONCE, &[(2, "1")]);
    let signed = signed_by(
        signed_by(
            unsigned_transaction(body.clone()),
            SignerRole::Owner,
            &owner_keys,
        ),
        SignerRole::Guardian,
        &guardian_keys,
    );
    assert_eq!(signed.num_signatures(), 18);
    let network = NetworkId(NETWORK);
    let hash = signed.tx_hash(network);
    assert_eq!(
        signed.authorization.verify_signatures(&hash, schemes()),
        Ok(())
    );

    // A node takes it under a rule that asks for all twelve keys of the account and for a
    // guardian whose six keys all sign.
    let policy_of = |keys: &[SigningKey], row: Triplet, guardian, threshold_as_guardian| {
        let mut logical: Vec<LogicalKey> = keys
            .iter()
            .map(|key| LogicalKey::new(key.public_key().clone(), None).unwrap())
            .collect();
        logical.sort_by(|left, right| left.slots().next().cmp(&right.slots().next()));
        AccountPolicy::new(
            BoundedVec::new(logical).unwrap(),
            BoundedVec::new(vec![row]).unwrap(),
            BoundedVec::new(vec![row]).unwrap(),
            guardian,
            BoundedVec::new(vec![]).unwrap(),
            threshold_as_guardian,
            None,
        )
        .unwrap()
    };
    let guardian_address = address(0x47);
    let account = policy_of(
        &owner_keys,
        Triplet::new(true, 12, Delay::Zero).unwrap(),
        Some(guardian_address),
        None,
    );
    let guardian = policy_of(&guardian_keys, Triplet::INITIAL, None, Some(6));
    assert_eq!(
        signed.authorization.signers().authorize(
            PolicyAction::Transfer(TripletIndex::new(0).unwrap()),
            (body.sender, PolicyRef::Stored(&account)),
            || Some((guardian_address, PolicyRef::Stored(&guardian))),
            schemes(),
            &[],
        ),
        Ok(Delay::Zero)
    );

    // Each list is full: a thirteenth owner and a seventh guardian are refused, unsigned.
    assert_eq!(
        add_signature(signed.clone(), network, SignerRole::Owner, &fast_key(13)),
        Err(ActionError::TooManySignatures {
            role: SignerRole::Owner
        })
    );
    assert_eq!(
        add_signature(signed.clone(), network, SignerRole::Guardian, &fast_key(27)),
        Err(ActionError::TooManySignatures {
            role: SignerRole::Guardian
        })
    );
}

#[test]
fn test_a_list_takes_a_key_once() {
    let keys = [fast_key(1), fast_key(2), fast_key(3)];
    let owners = signed_by(
        unsigned_transaction(body(LATER_NONCE, &[(2, "1")])),
        SignerRole::Owner,
        &keys,
    );
    // The three keys hold the list's first, inner and last places, and each is refused again.
    for key in &keys {
        assert_eq!(
            add_signature(owners.clone(), NetworkId(NETWORK), SignerRole::Owner, key),
            Err(ActionError::DuplicateSigner {
                role: SignerRole::Owner
            })
        );
    }
    // The same key may sign once in each list: whether it may sign as the guardian is the
    // node's to say.
    let both = signed_by(owners, SignerRole::Guardian, [&keys[0]]);
    assert_eq!(both.num_signatures(), 4);
    assert_eq!(
        add_signature(both, NetworkId(NETWORK), SignerRole::Guardian, &keys[0]),
        Err(ActionError::DuplicateSigner {
            role: SignerRole::Guardian
        })
    );
}

#[test]
fn test_a_recovery_is_the_guardian_s_alone_for_the_account_it_names() {
    let guardian = slh_sha2_account();
    let guarded = address(0x33);
    let proposed_policy = policy_view(guardian.policy());
    let recovery = |sender: Option<String>, nonce: u64| ActionRequest {
        sender,
        nonce,
        ..later_request(
            SigningMode::Guardian,
            ActionKindRequest::ChangePolicy {
                triplet_index: 1,
                proposed_policy: proposed_policy.clone(),
            },
        )
    };
    assert_eq!(
        tx_body(guardian.address(), &recovery(None, LATER_NONCE)),
        Err(ActionError::RecoveryWithoutSender)
    );
    let at_zero = tx_body(
        guardian.address(),
        &recovery(Some(to_hex(guarded.as_bytes())), 0),
    )
    .unwrap();
    assert_eq!(at_zero.sender, guarded);
    let body = tx_body(
        guardian.address(),
        &recovery(Some(to_hex(guarded.as_bytes())), LATER_NONCE),
    )
    .unwrap();
    assert_eq!(body.check(schemes()), Ok(()));
    let mut recovery_context = context(&[], 1_000_000);
    let preview = |ctx: &PreviewContext| {
        preview_action(guardian.address(), &body, SigningMode::Guardian, ctx)
    };
    assert_eq!(preview(&recovery_context), Err(ActionError::NoSenderPolicy));
    recovery_context.policy = Some(proposed_policy);
    preview(&recovery_context).unwrap();
    let signed = signed_by(
        unsigned_transaction(body),
        SignerRole::Guardian,
        [guardian.signing_key()],
    );
    check_signatures(&signed, None, Some(guardian.signing_key()));
}

#[test]
fn test_refuses_more_new_recipients_than_a_body_pays_for_before_parsing_them() {
    let body = body(LATER_NONCE, &[(2, "1")]);
    let mut sixteen = context(&[], 1_000_000);
    sixteen.new_recipients = (0..16).map(|index| address_hex(index + 1)).collect();
    // Of the sixteen, only the transfer's recipient, address 2, counts.
    assert_eq!(
        preview_action(sender(), &body, SigningMode::Owner, &sixteen),
        preview_action(
            sender(),
            &body,
            SigningMode::Owner,
            &context(&[address(2)], 1_000_000)
        )
    );
    // The seventeenth is not even an address: the length is refused first.
    let mut seventeen = sixteen.clone();
    seventeen.new_recipients.push("not hex".to_owned());
    assert_eq!(
        preview_action(sender(), &body, SigningMode::Owner, &seventeen),
        Err(ActionError::TooManyNewRecipients {
            num_new_recipients: 17
        })
    );
}

#[test]
fn test_prices_a_change_by_the_policy_it_leaves() {
    let mut proposed_policy = policy_view(slh_sha2_account().policy());
    proposed_policy.transfer_triplets[0].delay = Delay::TenMinutes.tag();
    let proposal = |proposed_policy| {
        tx_body(
            sender(),
            &later_request(
                SigningMode::Owner,
                ActionKindRequest::ChangePolicy {
                    triplet_index: 0,
                    proposed_policy,
                },
            ),
        )
    };
    let body = proposal(proposed_policy.clone()).unwrap();
    let Action::ChangePolicy {
        proposed_policy: changed,
        ..
    } = &body.action
    else {
        panic!("expected policy replacement");
    };
    let preview = preview_action(
        sender(),
        &body,
        SigningMode::Owner,
        &context(&[], 1_000_000),
    )
    .unwrap();
    assert_eq!(
        preview.gas,
        48_384
            + 16 * (u64::try_from(preview.body_bytes).unwrap() + 2)
            + 1_500
            + 1_000_000
            + 2_048 * u64::try_from(changed.encode().len()).unwrap()
    );
    assert_eq!(preview.total_amount, "0");
    let replacement = PreviewContext {
        policy: Some(proposed_policy.clone()),
        ..context(&[], 1_000_000)
    };
    let replacing = preview_action(sender(), &body, SigningMode::Owner, &replacement).unwrap();
    assert_eq!(
        preview.gas - replacing.gas,
        1_000_000 + (2_048 - 256) * u64::try_from(changed.encode().len()).unwrap()
    );
    proposed_policy.transfer_triplets[0].owner_threshold = 2;
    assert!(matches!(
        proposal(proposed_policy),
        Err(ActionError::Policy(_))
    ));
}

#[test]
fn test_an_alert_prices_the_log_and_history_reads() {
    let alert = |level| {
        tx_body(
            sender(),
            &later_request(SigningMode::Owner, ActionKindRequest::Alert { level }),
        )
    };
    assert_eq!(
        alert(3).map(|body| body.action),
        Ok(Action::Alert {
            level: Delay::TwoHours
        })
    );
    assert_eq!(alert(2), Err(ActionError::AlertLevel { level: 2 }));
    let body = alert(3).unwrap();
    let preview = preview_action(sender(), &body, SigningMode::Owner, &context(&[], 10)).unwrap();
    assert_eq!(preview.gas + 24_000, preview.max_gas);
    assert_eq!(
        preview.gas,
        48_384 + 16 * (u64::try_from(preview.body_bytes).unwrap() + 2) + 1_500 + 5_000
    );
    assert_eq!(preview.total_amount, "0");
}

#[test]
fn test_a_transfer_that_waits_pays_for_its_row_of_the_queue() {
    let body = body(LATER_NONCE, &[(2, "1003"), (3, "20")]);
    let waiting = |new_recipients: &[Address]| PreviewContext {
        waits: Some(true),
        ..context(new_recipients, 1_000_000)
    };
    let preview = |context| preview_action(sender(), &body, SigningMode::Owner, &context).unwrap();
    // `starknet-pq-ledger-core`'s bound is the dearest effect: transfers that wait and pay for a
    // record for every distinct recipient. Waiting with both recipients new is exactly that.
    let both_new = preview(waiting(&[address(2), address(3)]));
    assert_eq!(both_new.gas + 48_000, both_new.max_gas);
    // Each recipient that has a record saves the record the row pays for.
    assert_eq!(
        preview(waiting(&[address(2)])).gas,
        both_new.gas - 1_000_000
    );
    assert_eq!(preview(waiting(&[])).gas, both_new.gas - 2_000_000);
    // A transfer that waits costs more than one that pays in its block.
    assert!(preview(waiting(&[])).gas > preview(context(&[], 1_000_000)).gas);
    // Admission needs the fee at this head. Release checks the principal later.
    assert_eq!(both_new.total_amount, "1023");
    let mut at_fee = waiting(&[address(2), address(3)]);
    at_fee.balance = both_new.estimated_fee;
    assert_eq!(preview(at_fee).balance_after.as_deref(), Some("0"));
    let mut short = waiting(&[address(2), address(3)]);
    short.balance = (2 * u128::from(both_new.gas) - 1).to_string();
    assert_eq!(preview(short).balance_after, None);
}

#[test]
fn test_a_transfer_waits_by_the_sender_s_transfer_delay_unless_the_page_says() {
    let body = body(LATER_NONCE, &[(2, "1000")]);
    let preview = |context| {
        preview_action(sender(), &body, SigningMode::Owner, &context)
            .unwrap()
            .gas
    };
    let mut delayed = policy_view(slh_sha2_account().policy());
    delayed.transfer_triplets[0].delay = Delay::TenMinutes.tag();
    let unsaid = |policy| PreviewContext {
        policy,
        waits: None,
        ..context(&[], 1_000_000)
    };
    let said = |waits| PreviewContext {
        waits: Some(waits),
        ..context(&[], 1_000_000)
    };
    // The initial policy has no transfer delay, and one in force of ten minutes makes it wait.
    assert_eq!(preview(unsaid(None)), preview(said(false)));
    assert_eq!(preview(unsaid(Some(delayed))), preview(said(true)));
    // The page's word wins: an alert of a watchtower makes it wait at no delay.
    assert_eq!(
        preview(PreviewContext {
            waits: Some(true),
            ..unsaid(None)
        }),
        preview(said(true))
    );
}
