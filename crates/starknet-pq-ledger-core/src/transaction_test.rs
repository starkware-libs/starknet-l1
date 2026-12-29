use std::fmt::Debug;
use std::str::FromStr;

use proptest::prelude::{any, prop_assert, prop_assert_eq, proptest};
use proptest::{collection, option, sample};
use serde_json::Value;
#[cfg(feature = "serde")]
use serde_json::json;

#[cfg(feature = "serde")]
use crate::to_prefixed_hex;

use super::*;
use crate::{
    LogicalKey, RoleListError, Signature, SignaturePosition, SigningKey, Triplet, decode_exact,
    lower_hex_digit_value,
};

proptest! {
    #[test]
    fn test_transaction_and_body_round_trip_with_exact_sizes(
        sender in any::<[u8; 32]>(),
        nonce in any::<u64>(),
        price in any::<u128>(),
        metadata in option::of(any::<[u8; 32]>()),
        action_tag in 0..3_u8,
        index in 0..6_u8,
        stop_actions in any::<bool>(),
        recipients in collection::vec((any::<[u8; 32]>(), any::<u128>()), 0..=16),
        level in 0..=11_u8,
        scheme in sample::select(SignatureScheme::ALL.to_vec()),
        owner_count in 0..=12_u8,
        guardian_count in 0..=6_u8,
    ) {
        let key = |byte| PublicKey::new(scheme, &[byte; 32]).unwrap();
        let index = TripletIndex::new(index).unwrap();
        let action = match action_tag {
            0 => Action::Transfer {
                triplet_index: index,
                token_id: TokenId::Strk,
                transfers: list(recipients.into_iter().map(|(address, amount)| {
                    Transfer { recipient: address.into(), amount: Amount(amount) }
                }).collect()),
            },
            1 => Action::ChangePolicy {
                triplet_index: index,
                stop_actions,
                proposed_policy: AccountPolicy::single_key(key(sender[0])),
            },
            _ => Action::Alert { level: decode_exact(&[level]).unwrap() },
        };
        let body = TxBody {
            version: TransactionVersion::V1,
            sender: sender.into(),
            nonce: Nonce(nonce),
            price: GasPrice(price),
            action,
            metadata: metadata.map(Metadata),
        };
        let bytes = body.encode();
        prop_assert_eq!(body.encoded_len(), bytes.len());
        prop_assert!(bytes.len() <= TxBody::MAX_ENCODED_BYTES);
        prop_assert_eq!(decode_exact::<TxBody>(&bytes), Ok(body.clone()));

        let role = |count| (0..count).map(|byte| {
            let signature = Signature::new(scheme, &vec![byte; scheme.signature_bytes()]).unwrap();
            Authorization::new(key(byte), signature).unwrap()
        }).collect();
        let transaction = Transaction {
            body,
            authorization: RoleLists::new(list(role(owner_count)), list(role(guardian_count))).unwrap(),
        };
        let bytes = transaction.encode();
        prop_assert_eq!(transaction.encoded_len(), bytes.len());
        prop_assert!(bytes.len() <= Transaction::MAX_ENCODED_BYTES);
        let decoded_transaction = Transaction::decode_exact(&bytes);
        prop_assert_eq!(decoded_transaction.as_ref(), Ok(&transaction));
        prop_assert_eq!(decode_exact::<Transaction>(&bytes), Ok(transaction));
    }
}

#[test]
fn test_transfer_id_binds_the_network_and_triplet_but_the_body_omits_the_network() {
    let transfers = Transfers::new(vec![Transfer {
        recipient: Address::from([0x33; 32]),
        amount: Amount(1000),
    }])
    .unwrap();
    let index = TripletIndex::new(2).unwrap();
    let payment = body(Action::Transfer {
        triplet_index: index,
        token_id: TokenId::Strk,
        transfers: transfers.clone(),
    });
    assert_eq!(payment.check(), Ok(()));
    assert_eq!(
        payment.action.policy_action(),
        PolicyAction::Transfer(index)
    );
    let bytes = payment.encode();
    let mut expected_bytes = vec![1, 0]; // Version and reserved flags.
    expected_bytes.extend([0x11; 32]);
    expected_bytes.extend(7_u64.to_le_bytes());
    expected_bytes.extend(5_u128.to_le_bytes());
    expected_bytes.extend([0, 2, 0, 0, 1]); // Transfer, third row, STRK, one recipient.
    expected_bytes.extend([0x33; 32]);
    expected_bytes.extend(1000_u128.to_le_bytes());
    expected_bytes.extend([0, 0]); // No metadata.
    assert_eq!(bytes, expected_bytes);
    let id = payment.tx_hash(ChainId::from_static("DEV_42"));
    assert_eq!(
        id.0.to_string(),
        "efefe3df3998667e4844c9ba9c8e7df463ae2eb96ddd5ed06b21a8704c93a945"
    );
    let other_triplet = body(Action::Transfer {
        triplet_index: TripletIndex::new(1).unwrap(),
        token_id: TokenId::Strk,
        transfers,
    });
    assert_eq!(
        other_triplet
            .tx_hash(ChainId::from_static("DEV_42"))
            .0
            .to_string(),
        "481f46379cd19e71bb33d0746a3dcee46b2d935338f6a095ec0af6cea83187f1"
    );

    let signature = SigningKey::slh_blake2s_128f(&[1; 48]).authorize_tx(&id);
    let transaction = Transaction {
        body: payment,
        authorization: RoleLists::new(list(vec![signature]), list(vec![])).unwrap(),
    };
    let mut wire = transaction.encode();
    assert_eq!(wire, [bytes, transaction.authorization.encode()].concat());
    let decoded_tx = decode_exact::<Transaction>(&wire).unwrap();
    assert_eq!(decoded_tx, transaction);
    assert_eq!(decoded_tx.authorization.verify_signatures(&id), Ok(()));
    assert_eq!(
        decoded_tx
            .authorization
            .verify_signatures(&decoded_tx.tx_hash(ChainId::from_static("DEV_43"))),
        Err(RoleListError::InvalidSignature(SignaturePosition::Sender(
            0
        )))
    );
    assert_eq!(
        decode_exact::<Transaction>(&wire[..wire.len() - 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
    wire.push(0);
    assert_eq!(
        decode_exact::<Transaction>(&wire),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn test_alert_has_only_a_level_and_triplet_indices_are_bounded() {
    let clear = Action::Alert { level: Delay::Zero };
    assert_eq!(clear.policy_action(), PolicyAction::Alert);
    assert_eq!(clear.encode(), [2, 0]);
    assert_eq!(decode_exact::<Action>(&[2, 0]), Ok(clear));
    assert_eq!(
        decode_exact::<Action>(&[2, 11]),
        Ok(Action::Alert {
            level: Delay::EightWeeks
        })
    );
    assert_eq!(
        decode_exact::<Action>(&[2, 12]),
        Err(DecodeError::UnknownTag {
            type_name: "Delay",
            tag: 12
        })
    );
    assert_eq!(
        decode_exact::<Action>(&[3]),
        Err(DecodeError::UnknownTag {
            type_name: "Action",
            tag: 3
        })
    );
    assert_eq!(
        decode_exact::<Action>(&[0, 0, 0, 0, 17]),
        Err(DecodeError::LengthOverCap {
            type_name: "Action.transfers",
            len: 17,
            cap: 16
        })
    );
    for tag in [0, 1] {
        assert_eq!(
            decode_exact::<Action>(&[tag, 6]),
            Err(DecodeError::Invalid {
                type_name: "TripletIndex",
                reason: "index exceeds the triplet list limit",
            })
        );
    }
}

#[test]
fn test_body_check_allows_empty_transfers_but_rejects_zero_amounts_and_non_alert_durations() {
    let index = TripletIndex::new(0).unwrap();
    let payment = |entries| {
        body(Action::Transfer {
            triplet_index: index,
            token_id: TokenId::Strk,
            transfers: list(entries),
        })
    };
    assert_eq!(payment(vec![]).check(), Ok(()));
    let transfer = Transfer {
        recipient: [3; 32].into(),
        amount: Amount(0),
    };
    assert_eq!(
        payment(vec![transfer]).check(),
        Err(TxBodyError::ZeroTransferAmount)
    );

    for tag in 0..=11 {
        let alert = decode_exact::<Action>(&[2, tag]).unwrap();
        let result = body(alert).check();
        if matches!(tag, 0 | 3..=9) {
            assert_eq!(result, Ok(()), "delay tag {tag}");
        } else {
            assert_eq!(
                result,
                Err(TxBodyError::InvalidAlertLevel),
                "delay tag {tag}"
            );
        }
    }
}

#[test]
fn test_recipient_rules_check_the_sender_then_the_first_unordered_pair() {
    let check = |addresses: &[u8]| {
        let entries = addresses
            .iter()
            .map(|&byte| Transfer {
                recipient: [byte; 32].into(),
                amount: Amount(1),
            })
            .collect();
        body(Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            token_id: TokenId::Strk,
            transfers: list(entries),
        })
        .check()
    };
    assert_eq!(check(&[1, 2, 3]), Ok(()));
    assert_eq!(check(&[0x11]), Err(TxBodyError::SelfTransfer));
    assert_eq!(check(&[2, 1, 0x11]), Err(TxBodyError::SelfTransfer));
    assert_eq!(check(&[2, 2, 1]), Err(TxBodyError::DuplicateRecipient));
    assert_eq!(check(&[1, 2, 1]), Err(TxBodyError::InvalidRecipientOrder));
}

#[test]
fn test_largest_policy_change_with_two_full_signature_lists() {
    let scheme = SignatureScheme::SlhDsaSha2_128f;
    let first_key = |byte| PublicKey::new(scheme, &[byte; 32]).unwrap();
    let keys = (1..=12)
        .map(|byte| {
            let second_key = PublicKey::new(SignatureScheme::SlhBlake2s128f, &[byte; 32]).unwrap();
            LogicalKey::new(first_key(byte), Some(second_key)).unwrap()
        })
        .collect();
    let triplets = list(
        (7..=12)
            .map(|count| Triplet::new(true, count, Delay::OneWeek).unwrap())
            .collect(),
    );
    let policy = AccountPolicy::new(
        list(keys),
        triplets.clone(),
        triplets,
        Some([8; 32].into()),
        list((1..=6).map(|byte| [byte; 32].into()).collect()),
        Some(6),
        Some(12),
    )
    .unwrap();
    let index = TripletIndex::new(5).unwrap();
    let mut change = body(Action::ChangePolicy {
        triplet_index: index,
        stop_actions: true,
        proposed_policy: policy,
    });
    change.metadata = Some(Metadata([0; 32]));
    assert_eq!(
        change.action.policy_action(),
        PolicyAction::ChangePolicy(index)
    );
    assert_eq!(change.check(), Ok(()));
    let bytes = change.encode();
    assert_eq!(bytes.len(), 1184);
    // The action's tag, the triplet index and the flag that cancels transfers.
    assert_eq!(&bytes[58..61], &[1, 5, 1]);

    // Fill both roles with maximum-width entries for a codec test, without signing.
    let signature = Signature::new(scheme, &vec![0; scheme.signature_bytes()]).unwrap();
    let role = |count| {
        (1..=count)
            .map(|byte| Authorization::new(first_key(byte), signature.clone()).unwrap())
            .collect()
    };
    let transaction = Transaction {
        body: change,
        authorization: RoleLists::new(list(role(12)), list(role(6))).unwrap(),
    };
    let wire = transaction.encode();
    assert_eq!(wire.len(), Transaction::MAX_ENCODED_BYTES);
    assert!(
        wire.len() <= 1 << 20,
        "a signed transaction must fit in 1 MiB"
    );
    assert_eq!(transaction.encoded_len(), wire.len());
    assert_eq!(transaction.body.encoded_len(), bytes.len());
    assert_eq!(decode_exact::<Transaction>(&wire), Ok(transaction));
}

#[test]
fn test_two_empty_lists_decode_but_cannot_authorize_an_initial_transfer() {
    let payment = body(Action::Transfer {
        triplet_index: TripletIndex::new(0).unwrap(),
        token_id: TokenId::Strk,
        transfers: list(vec![Transfer {
            recipient: [3; 32].into(),
            amount: Amount(1),
        }]),
    });
    let wire = [payment.encode(), vec![0, 0]].concat();
    let transaction = decode_exact::<Transaction>(&wire).unwrap();
    assert_eq!(transaction.encode(), wire);
    assert_eq!(
        transaction
            .authorization
            .verify_signatures(&payment.tx_hash(ChainId::from_static("DEV_42"))),
        Ok(())
    );
    assert_eq!(
        transaction.body.authorize(
            &transaction.authorization.signers(),
            |address| {
                assert_eq!(address, payment.sender);
                PolicyRef::Initial
            },
            &[]
        ),
        Err(SignerError::SenderCount {
            expected: 1,
            actual: 0
        })
    );
}

#[test]
fn test_duplicate_watcher_keeps_the_action_and_the_list_position() {
    let scheme = SignatureScheme::SlhBlake2s128f;
    let entry = Authorization::new(
        PublicKey::new(scheme, &[2; 32]).unwrap(),
        Signature::new(scheme, &vec![0; scheme.signature_bytes()]).unwrap(),
    )
    .unwrap()
    .encode();
    let wire = [
        body(Action::Alert {
            level: Delay::TwoHours,
        })
        .encode(),
        vec![2],
        entry.clone(),
        entry,
        vec![0],
        vec![1], // A trailing byte must not mask the earlier signer error.
    ]
    .concat();
    assert_eq!(
        Transaction::decode_exact(&wire),
        Err(TransactionDecodeError::InvalidSignatures {
            action: PolicyAction::Alert,
            error: RoleListError::DuplicateSigner(SignaturePosition::Sender(1))
        })
    );
}

#[test]
fn test_authorization_uses_the_active_guardian_and_rechecks_slot_safety() {
    let scheme = SignatureScheme::SlhBlake2s128f;
    let fallback = SignatureScheme::SlhDsaSha2_128f;
    let key = PublicKey::new(scheme, &[3; 32]).unwrap();
    let other = PublicKey::new(fallback, &[4; 32]).unwrap();
    let guardian = key.address();
    let active = AccountPolicy::new(
        list(vec![LogicalKey::new(key.clone(), Some(other)).unwrap()]),
        list(vec![Triplet::new(true, 1, Delay::OneDay).unwrap()]),
        list(vec![Triplet::INITIAL]),
        Some(guardian),
        list(vec![]),
        None,
        Some(1),
    )
    .unwrap();
    let payment = body(Action::Transfer {
        triplet_index: TripletIndex::new(0).unwrap(),
        token_id: TokenId::Strk,
        transfers: list(vec![Transfer {
            recipient: [3; 32].into(),
            amount: Amount(1),
        }]),
    });
    let signers = RoleLists::new(list(vec![key.clone()]), list(vec![key.clone()])).unwrap();
    let mut reads = Vec::new();
    let result = payment.authorize(
        &signers,
        |address| {
            reads.push(address);
            if address == payment.sender {
                PolicyRef::Stored(&active)
            } else {
                PolicyRef::Initial
            }
        },
        &[],
    );
    assert_eq!(reads, [payment.sender, guardian]);
    assert_eq!(result, Ok(Delay::OneDay));
    assert_eq!(
        payment.authorize(
            &signers,
            |address| if address == payment.sender {
                PolicyRef::Stored(&active)
            } else {
                PolicyRef::Initial
            },
            &[scheme]
        ),
        Err(SignerError::WrongScheme(SignaturePosition::Sender(0)))
    );
    let alert = body(Action::Alert { level: Delay::Zero });
    let watcher = RoleLists::new(list(vec![key]), list(vec![])).unwrap();
    assert_eq!(
        alert.authorize(
            &watcher,
            |address| {
                assert_eq!(address, alert.sender);
                PolicyRef::Stored(&active)
            },
            &[]
        ),
        Ok(Delay::Zero)
    );
}

#[test]
fn test_signature_errors_identify_the_action_and_entry() {
    let duplicate = TransactionDecodeError::InvalidSignatures {
        action: PolicyAction::Alert,
        error: RoleListError::DuplicateSigner(SignaturePosition::Sender(1)),
    };
    assert_eq!(
        duplicate.to_string(),
        "duplicate signer at sender signature 1 for watcher alert"
    );
}

/// `docs/transaction_vectors.json`: bodies, their encodings and their hashes, as an
/// implementation apart from this crate gives them (`docs/transaction_vectors.py`), for a third
/// one to check itself against.
const TRANSACTION_VECTORS: &str = include_str!("../../../docs/transaction_vectors.json");

/// Every vector's body encodes to the vector's bytes, hashes to its hash on the vector's network,
/// and is what those bytes decode to.
#[test]
fn test_bodies_encode_and_hash_as_the_vectors_say() {
    let vectors = transaction_vectors();
    let vectors = vectors["vectors"].as_array().expect("a list of vectors");
    let names: Vec<&str> = vectors.iter().map(|vector| text(&vector["name"])).collect();
    assert_eq!(
        names,
        [
            "one_transfer",
            "one_transfer_on_testnet",
            "one_transfer_with_metadata",
            "one_transfer_with_metadata_of_zeros",
            "sixteen_transfers_by_the_last_row",
            "change_to_the_initial_policy",
            "change_that_keeps_transfers",
            "change_to_a_zero_fee_cap",
            "change_to_a_guarded_policy",
            "change_to_the_largest_policy",
            "alert_cleared",
            "alert_of_two_hours",
            "alert_of_two_weeks",
        ]
    );
    for vector in vectors {
        let name = text(&vector["name"]);
        let chain_id = vector["chain_id"]
            .as_str()
            .unwrap()
            .parse::<ChainId>()
            .unwrap();
        let body = body_of_vector(&vector["body"]);
        let body_encoding = bytes_of_hex(&vector["body_encoding"]);
        let tx_hash = TxHash(digest_of_hex(&vector["tx_hash"]));
        assert_eq!(body.check(), Ok(()), "{name}");
        assert_eq!(body.encode(), body_encoding, "{name}");
        assert_eq!(body.encoded_len(), body_encoding.len(), "{name}");
        assert_eq!(body.tx_hash(chain_id), tx_hash, "{name}");
        assert_eq!(
            decode_exact::<TxBody>(&body_encoding),
            Ok(body.clone()),
            "{name}"
        );
        if name == "change_to_the_largest_policy" {
            assert_eq!(body_encoding.len(), TxBody::MAX_ENCODED_BYTES);
        }
        // A transaction is its body, then the counts of its two lists of signatures, and its
        // hash is the body's.
        let transaction = Transaction {
            body,
            authorization: RoleLists::new(list(vec![]), list(vec![])).expect("two empty lists"),
        };
        assert_eq!(
            transaction.encode(),
            [body_encoding, vec![0, 0]].concat(),
            "{name}"
        );
        assert_eq!(transaction.tx_hash(chain_id), tx_hash, "{name}");
    }
}

/// None of the vectors' undecodable encodings decodes, each for the reason its name gives.
#[test]
fn test_the_undecodable_encodings_of_the_vectors_do_not_decode() {
    let unknown_tag = |type_name, tag| DecodeError::UnknownTag { type_name, tag };
    let over_cap = |type_name, len, cap| DecodeError::LengthOverCap {
        type_name,
        len,
        cap,
    };
    let invalid = |type_name, reason| DecodeError::Invalid { type_name, reason };
    let unexpected_end = |needed, remaining| DecodeError::UnexpectedEnd { needed, remaining };
    let index_over_limit = invalid("TripletIndex", "index exceeds the triplet list limit");
    let unknown_token = invalid("TokenId", "only STRK is supported");
    let reserved_flags = invalid("TxBody.flags", "all flag bits are reserved");
    let invalid_metadata = invalid("TxBody.metadata", "length must be 0 or 32 bytes");
    let role_threshold = invalid(
        "AccountPolicy",
        "role threshold is zero or exceeds the number of logical keys",
    );
    let watcher_order = invalid(
        "AccountPolicy",
        "watcher addresses must be strictly increasing",
    );
    let zero_fee_cap = invalid(
        "AccountPolicy",
        "the delayed fee cap is zero but a transfer rule or a watcher can delay a transfer",
    );
    let expected_errors = [
        ("unknown_version_0", unknown_tag("TransactionVersion", 0)),
        ("unknown_version_2", unknown_tag("TransactionVersion", 2)),
        ("missing_flags", unexpected_end(1, 0)),
        ("reserved_flags", reserved_flags.clone()),
        ("reserved_high_flag", reserved_flags),
        ("unknown_action", unknown_tag("Action", 3)),
        ("transfer_triplet_index_6", index_over_limit.clone()),
        ("change_policy_triplet_index_6", index_over_limit),
        (
            "change_policy_stop_actions_2",
            unknown_tag("Action.stop_actions", 2),
        ),
        ("unknown_token", unknown_token.clone()),
        ("unknown_token_high_byte", unknown_token),
        ("truncated_token", unexpected_end(2, 1)),
        ("seventeen_transfers", over_cap("Action.transfers", 17, 16)),
        (
            "no_keys",
            invalid("AccountPolicy", "a policy requires a logical key"),
        ),
        ("thirteen_keys", over_cap("AccountPolicy.keys", 13, 12)),
        (
            "key_with_no_slots",
            DecodeError::Empty {
                type_name: "LogicalKey",
            },
        ),
        ("key_with_three_slots", over_cap("LogicalKey", 3, 2)),
        ("unknown_scheme_0", unknown_tag("SignatureScheme", 0)),
        ("unknown_scheme_5", unknown_tag("SignatureScheme", 5)),
        (
            "key_slots_of_one_hash_function",
            invalid(
                "LogicalKey",
                "both slots of a logical key use the same hash function",
            ),
        ),
        (
            "keys_out_of_order",
            invalid("AccountPolicy", "first slots must be strictly increasing"),
        ),
        (
            "slot_in_two_keys",
            invalid("AccountPolicy", "a public key occurs in two logical keys"),
        ),
        (
            "no_transfer_triplets",
            invalid("AccountPolicy", "each action needs a triplet"),
        ),
        (
            "seven_transfer_triplets",
            over_cap("AccountPolicy.transfer_triplets", 7, 6),
        ),
        (
            "seven_change_policy_triplets",
            over_cap("AccountPolicy.change_policy_triplets", 7, 6),
        ),
        (
            "triplet_guardian_byte_2",
            unknown_tag("Triplet.guardian_required", 2),
        ),
        (
            "triplet_without_signer",
            invalid("Triplet", "a triplet must require at least one signer"),
        ),
        (
            "triplet_of_thirteen_owners",
            invalid("Triplet", "owner threshold exceeds the logical key limit"),
        ),
        ("unknown_delay_12", unknown_tag("Delay", 12)),
        (
            "transfer_delay_of_two_weeks",
            invalid("AccountPolicy", "transfer delay exceeds one week"),
        ),
        (
            "repeated_triplet",
            invalid(
                "AccountPolicy",
                "a triplet occurs twice for the same action",
            ),
        ),
        (
            "more_owners_than_keys",
            invalid(
                "AccountPolicy",
                "owner count exceeds the number of logical keys",
            ),
        ),
        (
            "guardian_required_but_absent",
            invalid(
                "AccountPolicy",
                "a triplet requires a guardian but none is configured",
            ),
        ),
        ("guardian_byte_2", unknown_tag("AccountPolicy.guardian", 2)),
        ("seven_watchers", over_cap("AccountPolicy.watchers", 7, 6)),
        ("watchers_out_of_order", watcher_order.clone()),
        ("repeated_watcher", watcher_order),
        ("threshold_as_guardian_0", role_threshold.clone()),
        (
            "threshold_as_guardian_7",
            invalid(
                "AccountPolicy",
                "a guardian may require at most six signatures",
            ),
        ),
        ("threshold_as_watcher_above_keys", role_threshold),
        ("zero_fee_cap_with_a_delayed_transfer", zero_fee_cap.clone()),
        ("zero_fee_cap_with_a_watcher", zero_fee_cap),
        ("unknown_alert_delay_12", unknown_tag("Delay", 12)),
        ("metadata_length_1", invalid_metadata.clone()),
        ("metadata_length_31", invalid_metadata.clone()),
        ("metadata_length_33", invalid_metadata.clone()),
        ("metadata_length_256", invalid_metadata),
        ("metadata_cut_short", unexpected_end(32, 31)),
        ("trailing_byte", DecodeError::TrailingBytes { num_bytes: 1 }),
        ("truncated_metadata_length", unexpected_end(2, 1)),
        ("no_metadata_length", unexpected_end(2, 0)),
        ("empty", unexpected_end(1, 0)),
    ];
    let vectors = transaction_vectors();
    let undecodable = vectors["undecodable"].as_array().expect("a list");
    assert_eq!(
        undecodable
            .iter()
            .map(|entry| text(&entry["name"]))
            .collect::<Vec<_>>(),
        expected_errors.each_ref().map(|(name, _)| *name)
    );
    for (entry, (name, expected_error)) in undecodable.iter().zip(expected_errors) {
        assert_eq!(
            decode_exact::<TxBody>(&bytes_of_hex(&entry["encoding"])),
            Err(expected_error),
            "{name}"
        );
    }
}

/// `docs/signed_transaction_vectors.json`: signed transactions as a node takes them, with keys
/// and signatures from OpenSSL (`docs/signed_transaction_vectors.py`).
const SIGNED_TRANSACTION_VECTORS: &str =
    include_str!("../../../docs/signed_transaction_vectors.json");

/// Every signed vector is what this crate signs from the vector's seeds, byte for byte, decodes
/// to that transaction and verifies on the vector's network alone.
#[test]
fn test_signed_transactions_encode_and_verify_as_the_vectors_say() {
    let vectors = signed_transaction_vectors();
    let vectors = vectors["vectors"].as_array().expect("a list of vectors");
    let names: Vec<&str> = vectors.iter().map(|vector| text(&vector["name"])).collect();
    assert_eq!(
        names,
        [
            "transfer_signed_by_its_sender",
            "transfer_signed_by_three_owners_and_a_guardian",
            "policy_change_signed_by_the_guardian_alone",
            "alert_signed_by_a_watcher_on_testnet",
        ]
    );
    let num_signatures: Vec<(usize, usize)> = vectors
        .iter()
        .map(|vector| {
            let count = |role: &str| vector[role].as_array().expect("a list of signers").len();
            (count("sender_signers"), count("guardian_signers"))
        })
        .collect();
    assert_eq!(num_signatures, [(1, 0), (3, 1), (0, 1), (1, 0)]);
    for vector in vectors {
        let name = text(&vector["name"]);
        let chain_id = vector["chain_id"]
            .as_str()
            .unwrap()
            .parse::<ChainId>()
            .unwrap();
        let body = body_of_vector(&vector["body"]);
        let tx_hash = TxHash(digest_of_hex(&vector["tx_hash"]));
        let encoding = bytes_of_hex(&vector["encoding"]);
        assert_eq!(body.tx_hash(chain_id), tx_hash, "{name}");
        let transaction = Transaction {
            body,
            authorization: RoleLists::new(
                authorizations_of_vector(&vector["sender_signers"], &tx_hash),
                authorizations_of_vector(&vector["guardian_signers"], &tx_hash),
            )
            .expect("lists in the order of their keys"),
        };
        assert_eq!(transaction.encode(), encoding, "{name}");
        assert_eq!(transaction.encoded_len(), encoding.len(), "{name}");
        assert_eq!(
            decode_exact::<Transaction>(&encoding),
            Ok(transaction.clone()),
            "{name}"
        );
        assert_eq!(transaction.body.check(), Ok(()), "{name}");
        assert_eq!(
            transaction.authorization.verify_signatures(&tx_hash),
            Ok(()),
            "{name}"
        );

        // On another network the hash differs, so the first signature does not verify.
        let first_position = if transaction.authorization.sender().is_empty() {
            SignaturePosition::Guardian(0)
        } else {
            SignaturePosition::Sender(0)
        };
        assert_eq!(
            transaction
                .authorization
                .verify_signatures(&transaction.tx_hash(ChainId::from_static("OTHER"))),
            Err(RoleListError::InvalidSignature(first_position)),
            "{name}"
        );

        // The last signature ends the encoding, or precedes the count of an empty guardian
        // list: with its last byte changed, the transaction still decodes and that signature
        // does not verify.
        let (last_position, signature_end) = match transaction.authorization.guardian().len() {
            0 => (
                SignaturePosition::Sender(transaction.authorization.sender().len() - 1),
                encoding.len() - 1,
            ),
            num_guardian_signatures => (
                SignaturePosition::Guardian(num_guardian_signatures - 1),
                encoding.len(),
            ),
        };
        let mut tampered_encoding = encoding;
        tampered_encoding[signature_end - 1] ^= 1;
        let tampered = decode_exact::<Transaction>(&tampered_encoding).expect("a transaction");
        assert_eq!(
            tampered.authorization.verify_signatures(&tx_hash),
            Err(RoleListError::InvalidSignature(last_position)),
            "{name}"
        );
    }
}

/// Every vector's sender is the address of the first owner's key (the first vector's first
/// sender signer), as that of an account that never changed its policy, and each signer's key
/// and address are its seed's.
#[test]
fn test_the_signers_of_the_vectors_have_the_keys_and_addresses_of_their_seeds() {
    let vectors = signed_transaction_vectors();
    let first_owner = address_of_hex(&vectors["vectors"][0]["sender_signers"][0]["address"]);
    let mut num_signers = 0;
    for vector in vectors["vectors"].as_array().expect("a list of vectors") {
        assert_eq!(
            address_of_hex(&vector["body"]["sender"]),
            first_owner,
            "{}",
            text(&vector["name"])
        );
        for role in ["sender_signers", "guardian_signers"] {
            for signer in vector[role].as_array().expect("a list of signers") {
                let signing_key = signing_key_of_vector(signer);
                assert_eq!(signing_key.public_key(), &public_key_of_vector(signer));
                assert_eq!(signing_key.address(), address_of_hex(&signer["address"]));
                num_signers += 1;
            }
        }
    }
    assert_eq!(num_signers, 7);
}

/// None of the signed vectors' undecodable encodings decodes, each for the reason its name
/// gives.
#[test]
fn test_the_undecodable_signed_encodings_of_the_vectors_do_not_decode() {
    let unknown_tag = |type_name, tag| {
        TransactionDecodeError::Encoding(DecodeError::UnknownTag { type_name, tag })
    };
    let over_cap = |type_name, len, cap| {
        TransactionDecodeError::Encoding(DecodeError::LengthOverCap {
            type_name,
            len,
            cap,
        })
    };
    let unexpected_end = |needed, remaining| {
        TransactionDecodeError::Encoding(DecodeError::UnexpectedEnd { needed, remaining })
    };
    let invalid_list = |error| TransactionDecodeError::InvalidSignatures {
        action: PolicyAction::Transfer(TripletIndex::new(0).expect("an index under six")),
        error,
    };
    let expected_errors = [
        ("no_lists", unexpected_end(1, 0)),
        ("no_guardian_list", unexpected_end(1, 0)),
        (
            "trailing_byte",
            TransactionDecodeError::Encoding(DecodeError::TrailingBytes { num_bytes: 1 }),
        ),
        (
            "thirteen_sender_signatures",
            over_cap("RoleLists.sender", 13, 12),
        ),
        (
            "seven_guardian_signatures",
            over_cap("RoleLists.guardian", 7, 6),
        ),
        ("unknown_scheme_0", unknown_tag("SignatureScheme", 0)),
        ("unknown_scheme_5", unknown_tag("SignatureScheme", 5)),
        ("signature_cut_short", unexpected_end(1, 0)),
        (
            "sender_keys_out_of_order",
            invalid_list(RoleListError::InvalidOrder(SignaturePosition::Sender(1))),
        ),
        (
            "guardian_key_twice",
            invalid_list(RoleListError::DuplicateSigner(SignaturePosition::Guardian(
                1,
            ))),
        ),
    ];
    let vectors = signed_transaction_vectors();
    let undecodable = vectors["undecodable"].as_array().expect("a list");
    assert_eq!(
        undecodable
            .iter()
            .map(|entry| text(&entry["name"]))
            .collect::<Vec<_>>(),
        expected_errors.each_ref().map(|(name, _)| *name)
    );
    for (entry, (name, expected_error)) in undecodable.iter().zip(expected_errors) {
        let bytes = bytes_of_hex(&entry["encoding"]);
        let generic_error = match &expected_error {
            TransactionDecodeError::Encoding(error) => error,
            TransactionDecodeError::InvalidSignatures { .. } => &INVALID_ROLE_LIST,
        };
        assert_eq!(
            decode_exact::<Transaction>(&bytes).as_ref(),
            Err(generic_error),
            "{name}"
        );
        assert_eq!(
            Transaction::decode_exact(&bytes),
            Err(expected_error),
            "{name}"
        );
    }
}

fn body(action: Action) -> TxBody {
    TxBody {
        version: TransactionVersion::V1,
        sender: Address::from([0x11; 32]),
        nonce: Nonce(7),
        price: GasPrice(5),
        action,
        metadata: None,
    }
}

fn list<T, const MAX: u16>(items: Vec<T>) -> BoundedVec<T, MAX> {
    BoundedVec::new(items).unwrap()
}

fn transaction_vectors() -> Value {
    serde_json::from_str(TRANSACTION_VECTORS).expect("docs/transaction_vectors.json is JSON")
}

fn signed_transaction_vectors() -> Value {
    serde_json::from_str(SIGNED_TRANSACTION_VECTORS)
        .expect("docs/signed_transaction_vectors.json is JSON")
}

fn text(value: &Value) -> &str {
    value.as_str().expect("a string")
}

/// The integer `value` holds: a JSON number, or a decimal string where it may not fit one.
fn integer<Integer: FromStr>(value: &Value) -> Integer
where
    Integer::Err: Debug,
{
    match value {
        Value::String(digits) => digits.parse(),
        number => number.to_string().parse(),
    }
    .expect("an integer of the field's width")
}

/// The bytes `value` writes as `0x` and lowercase hex digits.
fn bytes_of_hex(value: &Value) -> Vec<u8> {
    let digits = text(value).strip_prefix("0x").expect("hex starts with 0x");
    assert_eq!(digits.len() % 2, 0, "whole bytes");
    digits
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = lower_hex_digit_value(pair[0]).expect("a lowercase hex digit");
            let low = lower_hex_digit_value(pair[1]).expect("a lowercase hex digit");
            high << 4 | low
        })
        .collect()
}

fn digest_of_hex(value: &Value) -> Digest {
    Digest(bytes_of_hex(value).try_into().expect("32 bytes"))
}

fn address_of_hex(value: &Value) -> Address {
    Address(digest_of_hex(value))
}

/// `read` of `value`, or `None` where the vector writes `null`.
fn optional<Field>(value: &Value, read: impl FnOnce(&Value) -> Field) -> Option<Field> {
    (!value.is_null()).then(|| read(value))
}

/// `read` of each item of the list `value` writes, in its order.
fn list_of_vector<Item, const MAX: u16>(
    value: &Value,
    read: impl Fn(&Value) -> Item,
) -> BoundedVec<Item, MAX> {
    list(value.as_array().expect("a list").iter().map(read).collect())
}

/// The delay a vector writes as its duration in seconds.
fn delay_of_seconds(value: &Value) -> Delay {
    let seconds: u64 = integer(value);
    [
        Delay::Zero,
        Delay::TenMinutes,
        Delay::ThirtyMinutes,
        Delay::TwoHours,
        Delay::SixHours,
        Delay::OneDay,
        Delay::TwoDays,
        Delay::FourDays,
        Delay::OneWeek,
        Delay::TwoWeeks,
        Delay::FourWeeks,
        Delay::EightWeeks,
    ]
    .into_iter()
    .find(|delay| delay.seconds() == seconds)
    .expect("the duration of a delay")
}

fn triplet_index_of_vector(value: &Value) -> TripletIndex {
    TripletIndex::new(integer(value)).expect("an index below MAX_TRIPLETS")
}

fn triplet_of_vector(triplet: &Value) -> Triplet {
    Triplet::new(
        triplet["guardian_required"].as_bool().expect("a boolean"),
        integer(&triplet["owner_threshold"]),
        delay_of_seconds(&triplet["delay_seconds"]),
    )
    .expect("a triplet")
}

/// The public key a vector writes as its scheme's name and its bytes.
fn public_key_of_vector(slot: &Value) -> PublicKey {
    let scheme = match text(&slot["scheme"]) {
        "slh_dsa_sha2_128s" => SignatureScheme::SlhDsaSha2_128s,
        "slh_blake2s_128s" => SignatureScheme::SlhBlake2s128s,
        "slh_blake2s_128f" => SignatureScheme::SlhBlake2s128f,
        "slh_dsa_sha2_128f" => SignatureScheme::SlhDsaSha2_128f,
        other => panic!("a scheme named {other}"),
    };
    PublicKey::new(scheme, &bytes_of_hex(&slot["public_key"])).expect("a key of the scheme")
}

/// The signing key a vector writes as its scheme's name and its seed.
fn signing_key_of_vector(signer: &Value) -> SigningKey {
    SigningKey::from_seed(
        public_key_of_vector(signer).scheme(),
        &bytes_of_hex(&signer["seed"]),
    )
    .expect("a seed of the scheme")
}

/// The authorizations of `tx_hash` by the signers a vector lists, in its order.
fn authorizations_of_vector<const MAX: u16>(
    signers: &Value,
    tx_hash: &TxHash,
) -> BoundedVec<Authorization, MAX> {
    list_of_vector(signers, |signer| {
        signing_key_of_vector(signer).authorize_tx(tx_hash)
    })
}

/// The logical key a vector writes as the list of its slots.
fn logical_key_of_vector(slots: &Value) -> LogicalKey {
    let mut slots = slots
        .as_array()
        .expect("a list of slots")
        .iter()
        .map(public_key_of_vector);
    let first_slot = slots.next().expect("a first slot");
    let second_slot = slots.next();
    assert_eq!(slots.count(), 0, "at most two slots");
    LogicalKey::new(first_slot, second_slot).expect("slots of two hash functions")
}

/// The policy a vector writes field by field, `null` for a field the policy does not have.
fn policy_of_vector(policy: &Value) -> AccountPolicy {
    AccountPolicy::new(
        list_of_vector(&policy["keys"], logical_key_of_vector),
        list_of_vector(&policy["transfer_triplets"], triplet_of_vector),
        list_of_vector(&policy["change_policy_triplets"], triplet_of_vector),
        optional(&policy["guardian"], address_of_hex),
        list_of_vector(&policy["watchers"], address_of_hex),
        optional(&policy["threshold_as_guardian"], integer),
        optional(&policy["threshold_as_watcher"], integer),
    )
    .expect("a policy")
    .with_delayed_fee_cap(Amount(integer(&policy["delayed_fee_cap"])))
    .expect("a fee cap the policy can have")
}

/// The action a vector writes, under the one key that names it.
fn action_of_vector(action: &Value) -> Action {
    let fields = action.as_object().expect("an object");
    assert_eq!(fields.len(), 1, "one action");
    let (action_name, action_fields) = fields.iter().next().expect("one field");
    match action_name.as_str() {
        "transfer" => Action::Transfer {
            triplet_index: triplet_index_of_vector(&action_fields["triplet_index"]),
            token_id: match integer::<u16>(&action_fields["token_id"]) {
                0 => TokenId::Strk,
                other => panic!("unknown token ID {other}"),
            },
            transfers: list_of_vector(&action_fields["transfers"], |transfer| Transfer {
                recipient: address_of_hex(&transfer["recipient"]),
                amount: Amount(integer(&transfer["amount"])),
            }),
        },
        "change_policy" => Action::ChangePolicy {
            triplet_index: triplet_index_of_vector(&action_fields["triplet_index"]),
            stop_actions: action_fields["stop_actions"].as_bool().unwrap(),
            proposed_policy: policy_of_vector(&action_fields["policy"]),
        },
        "alert_seconds" => Action::Alert {
            level: delay_of_seconds(action_fields),
        },
        other => panic!("an unknown action {other}"),
    }
}

/// The body a vector writes field by field.
fn body_of_vector(body: &Value) -> TxBody {
    TxBody {
        version: TransactionVersion::from_number(integer(&body["version"])).expect("a version"),
        sender: address_of_hex(&body["sender"]),
        nonce: Nonce(integer(&body["nonce"])),
        price: GasPrice(integer(&body["price"])),
        action: action_of_vector(&body["action"]),
        metadata: optional(&body["metadata"], |metadata| {
            Metadata(bytes_of_hex(metadata).try_into().expect("32 bytes"))
        }),
    }
}

// The encodings of the values a transaction is made of have no external spec or reference
// vectors yet: the spec of record is this crate's documented encoding (see the `encoding`
// module), so the expected bytes below are written out by hand from that documentation, not
// produced by the code under test.

fn digest(byte: u8) -> Digest {
    Digest([byte; 32])
}

fn transfers_of(amounts: &[u128]) -> Vec<Transfer> {
    amounts
        .iter()
        .map(|amount| Transfer {
            recipient: Address(digest(0x33)),
            amount: Amount(*amount),
        })
        .collect()
}

#[test]
fn test_a_transfer_is_its_recipient_then_its_amount_in_little_endian() {
    let transfer = Transfer {
        recipient: Address(digest(0x22)),
        amount: Amount(0x0102),
    };
    let mut expected = vec![0x22; 32];
    expected.extend([0x02, 0x01]);
    expected.extend([0; 14]);
    assert_eq!(transfer.encode(), expected);
    assert_eq!(expected.len(), TRANSFER_BYTES);
    assert_eq!(decode_exact::<Transfer>(&expected), Ok(transfer));
    // One byte short, and one byte too many.
    assert_eq!(
        decode_exact::<Transfer>(&expected[..TRANSFER_BYTES - 1]),
        Err(DecodeError::UnexpectedEnd {
            needed: 16,
            remaining: 15
        })
    );
    expected.push(0);
    assert_eq!(
        decode_exact::<Transfer>(&expected),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
}

#[test]
fn test_an_amount_and_a_nonce_are_little_endian_of_their_widths() {
    assert_eq!(Amount(1).encode().len(), AMOUNT_BYTES);
    assert_eq!(
        decode_exact::<Amount>(&Amount(u128::MAX).encode()),
        Ok(Amount(u128::MAX))
    );
    let mut nonce_bytes = vec![7];
    nonce_bytes.extend([0; 7]);
    assert_eq!(Nonce(7).encode(), nonce_bytes);
    assert_eq!(nonce_bytes.len(), NONCE_BYTES);
    assert_eq!(decode_exact::<Nonce>(&nonce_bytes), Ok(Nonce(7)));
}

#[test]
fn test_a_list_of_transfers_holds_at_most_the_cap() {
    assert_eq!(
        Transfers::new(transfers_of(&[1; MAX_RECIPIENTS])).map(|transfers| transfers.len()),
        Ok(MAX_RECIPIENTS)
    );
    assert!(Transfers::new(transfers_of(&[1; MAX_RECIPIENTS + 1])).is_err());
}

#[test]
fn test_total_amount_sums_a_list_of_transfers_and_reports_overflow() {
    assert_eq!(total_amount(&[]), Some(Amount(0)));
    assert_eq!(
        total_amount(&transfers_of(&[1, 2, 999])),
        Some(Amount(1_002))
    );
    assert_eq!(
        total_amount(&transfers_of(&[u128::MAX - 1, 1])),
        Some(Amount(u128::MAX))
    );
    assert_eq!(total_amount(&transfers_of(&[u128::MAX, 1])), None);
    assert_eq!(total_amount(&transfers_of(&[1, u128::MAX, 0])), None);
}

#[test]
fn test_an_amount_checked_add_gives_the_sum_up_to_the_largest_u128_and_none_past_it() {
    assert_eq!(
        Amount(u128::MAX - 1).checked_add(Amount(1)),
        Some(Amount(u128::MAX))
    );
    assert_eq!(Amount(u128::MAX).checked_add(Amount(1)), None);
}

#[test]
fn test_an_amount_checked_sub_gives_the_difference_down_to_zero_and_none_below_it() {
    assert_eq!(Amount(7).checked_sub(Amount(7)), Some(Amount(0)));
    assert_eq!(Amount(7).checked_sub(Amount(8)), None);
}

#[test]
fn test_amount_and_nonce_display_their_values() {
    assert_eq!(Amount(1_234).to_string(), "1234");
    assert_eq!(Nonce(42).to_string(), "42");
}

#[test]
fn test_newtypes_deref_to_their_inner_value() {
    assert_eq!(*Amount(9), 9);
    assert_eq!(*Nonce(3), 3);
    assert_eq!(*Address(digest(4)), digest(4));
}

#[test]
fn test_positive_amounts_rejects_a_zero_transfer() {
    assert!(have_positive_amounts(&[]));
    assert!(have_positive_amounts(&transfers_of(&[1, u128::MAX])));
    for with_a_zero in [&[0][..], &[0, 1], &[1, 0], &[1, 0, 1]] {
        assert!(
            !have_positive_amounts(&transfers_of(with_a_zero)),
            "{with_a_zero:?}"
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn test_a_body_writes_the_name_of_its_action_beside_the_fields_of_the_action() {
    let hex = |byte: u8| to_prefixed_hex(&[byte; 32]);
    let with_action = |action: Value| {
        let mut fields = json!({
            "version": 1, "sender": hex(0x11), "nonce": "7", "price": "5",
            "metadata": null
        });
        fields
            .as_object_mut()
            .unwrap()
            .extend(action.as_object().unwrap().clone());
        fields
    };
    let transfer = body(Action::Transfer {
        triplet_index: TripletIndex::new(1).unwrap(),
        token_id: TokenId::Strk,
        transfers: list(transfers_of(&[u128::MAX, 1])),
    });
    assert_eq!(
        serde_json::to_value(&transfer).unwrap(),
        with_action(json!({
            "action": "transfer",
            "triplet_index": 1,
            "token_id": 0,
            "transfers": [
                {"recipient": hex(0x33), "amount": u128::MAX.to_string()},
                {"recipient": hex(0x33), "amount": "1"}
            ]
        }))
    );
    let policy = AccountPolicy::single_key(
        PublicKey::new(SignatureScheme::SlhBlake2s128f, &[0x22; 32]).unwrap(),
    );
    for stop_actions in [true, false] {
        let change = body(Action::ChangePolicy {
            triplet_index: TripletIndex::new(0).unwrap(),
            stop_actions,
            proposed_policy: policy.clone(),
        });
        assert_eq!(
            serde_json::to_value(&change).unwrap(),
            with_action(json!({
                "action": "change_policy",
                "triplet_index": 0,
                "stop_actions": stop_actions,
                "proposed_policy": serde_json::to_value(&policy).unwrap()
            }))
        );
    }
    let alert = body(Action::Alert {
        level: Delay::SixHours,
    });
    assert_eq!(
        serde_json::to_value(&alert).unwrap(),
        with_action(json!({"action": "alert", "level": 4}))
    );
}

#[cfg(feature = "serde")]
#[test]
fn test_a_body_writes_its_metadata_as_hex_in_byte_order_and_none_as_null() {
    let alert = body(Action::Alert {
        level: Delay::TwoHours,
    });
    assert_eq!(
        serde_json::to_value(&alert).unwrap()["metadata"],
        Value::Null
    );
    let metadata_bytes: [u8; METADATA_BYTES] =
        core::array::from_fn(|index| 0x40 + u8::try_from(index).unwrap());
    let with_metadata = |metadata| {
        serde_json::to_value(TxBody {
            metadata: Some(Metadata(metadata)),
            ..alert.clone()
        })
        .unwrap()["metadata"]
            .clone()
    };
    assert_eq!(
        with_metadata([0; METADATA_BYTES]),
        format!("0x{}", "00".repeat(METADATA_BYTES))
    );
    assert_eq!(
        with_metadata(metadata_bytes),
        "0x404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f"
    );
}
