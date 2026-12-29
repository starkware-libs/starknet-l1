use serde_json::json;
use starknet_pq_p2p::hash::{BlockHash, Digest};
use starknet_pq_p2p::units::Height;

use serde_json::Value;

use super::*;

fn head_ref() -> HeadRef {
    HeadRef {
        hash: BlockHash(Digest([0xaa; 32])),
        height: Height(9),
    }
}

/// Every error with its code, its name and its data: the table of the design's "Errors".
fn errors() -> Vec<(ApiError, i32, &'static str, Option<Value>)> {
    let signature = Some(json!({"role":"owner","signature_index":2}));
    let role = Role::Owner;
    let signature_index = 2;
    let pool_tx_hash = TxHash(Digest([2; 32]));
    let replacement = Some(json!({"pool_tx_hash": format!("0x{}", "02".repeat(32))}));
    vec![
        (ApiError::InvalidParams, -32602, "Invalid params", None),
        (
            ApiError::MalformedTransaction,
            1,
            "MALFORMED_TRANSACTION",
            None,
        ),
        (
            ApiError::InvalidSignature {
                role,
                signature_index,
            },
            2,
            "INVALID_SIGNATURE",
            signature.clone(),
        ),
        (
            ApiError::DuplicateSigner {
                role,
                signature_index,
            },
            3,
            "DUPLICATE_SIGNER",
            signature.clone(),
        ),
        (
            ApiError::InvalidSignatureOrder {
                role,
                signature_index,
            },
            4,
            "INVALID_SIGNATURE_ORDER",
            signature.clone(),
        ),
        (
            ApiError::SignatureCountMismatch {
                role: Role::Guardian,
                expected: 2,
                actual: 1,
            },
            5,
            "SIGNATURE_COUNT_MISMATCH",
            Some(json!({"role":"guardian","expected":2,"actual":1})),
        ),
        (
            ApiError::UnauthorizedKey {
                role,
                signature_index,
            },
            6,
            "UNAUTHORIZED_KEY",
            signature.clone(),
        ),
        (
            ApiError::WrongSignatureScheme {
                role,
                signature_index,
            },
            7,
            "WRONG_SIGNATURE_SCHEME",
            signature,
        ),
        (
            ApiError::RoleDisabled {
                role: Role::Watcher,
            },
            8,
            "ROLE_DISABLED",
            Some(json!({"role":"watcher"})),
        ),
        (
            ApiError::InvalidTripletIndex,
            9,
            "INVALID_TRIPLET_INDEX",
            None,
        ),
        (
            ApiError::NonceTooLow {
                expected_nonce: Nonce(4),
            },
            10,
            "NONCE_TOO_LOW",
            Some(json!({"expected_nonce":"4"})),
        ),
        (
            ApiError::NonceTooHigh {
                expected_nonce: Nonce(7),
            },
            11,
            "NONCE_TOO_HIGH",
            Some(json!({"expected_nonce":"7"})),
        ),
        (ApiError::InsufficientFunds, 12, "INSUFFICIENT_FUNDS", None),
        (ApiError::PriceAboveMaximum, 13, "PRICE_ABOVE_MAXIMUM", None),
        (
            ApiError::ArithmeticOverflow,
            14,
            "ARITHMETIC_OVERFLOW",
            None,
        ),
        (
            ApiError::ZeroTransferAmount,
            16,
            "ZERO_TRANSFER_AMOUNT",
            None,
        ),
        (ApiError::TransferBlocked, 17, "TRANSFER_BLOCKED", None),
        (
            ApiError::InvalidAccountPolicy,
            18,
            "INVALID_ACCOUNT_POLICY",
            None,
        ),
        (
            ApiError::ChangeDelayLongerThanPending,
            19,
            "CHANGE_DELAY_LONGER_THAN_PENDING",
            None,
        ),
        (
            ApiError::ChangeReplacementTooEarly {
                replacement_allowed_at: 410,
            },
            20,
            "CHANGE_REPLACEMENT_TOO_EARLY",
            Some(json!({"replacement_allowed_at":"410"})),
        ),
        (ApiError::InvalidAlertLevel, 21, "INVALID_ALERT_LEVEL", None),
        (
            ApiError::AlertLevelUnchanged,
            22,
            "ALERT_LEVEL_UNCHANGED",
            None,
        ),
        (
            ApiError::AlertLoweringTooEarly {
                lowering_allowed_at: 8000,
            },
            23,
            "ALERT_LOWERING_TOO_EARLY",
            Some(json!({"lowering_allowed_at":"8000"})),
        ),
        (ApiError::PoolFull, 24, "POOL_FULL", None),
        (
            ApiError::ReplacementUnderpriced { pool_tx_hash },
            26,
            "REPLACEMENT_UNDERPRICED",
            replacement.clone(),
        ),
        (
            ApiError::ReplacementNotAllowed { pool_tx_hash },
            27,
            "REPLACEMENT_NOT_ALLOWED",
            replacement,
        ),
        (
            ApiError::HeadMoved { head: head_ref() },
            28,
            "HEAD_MOVED",
            Some(json!({"head": {"hash": format!("0x{}", "aa".repeat(32)), "height": "9"}})),
        ),
        (ApiError::SelfTransfer, 29, "SELF_TRANSFER", None),
        (
            ApiError::DuplicateRecipient,
            30,
            "DUPLICATE_RECIPIENT",
            None,
        ),
        (
            ApiError::InvalidRecipientOrder,
            31,
            "INVALID_RECIPIENT_ORDER",
            None,
        ),
        (ApiError::PriceBelowMinimum, 33, "PRICE_BELOW_MINIMUM", None),
        (
            ApiError::WrongPath { path: "/v0/submit" },
            34,
            "WRONG_PATH",
            Some(json!({"path":"/v0/submit"})),
        ),
        (ApiError::SubmissionBatch, 35, "SUBMISSION_BATCH", None),
        (
            ApiError::DelayedFeeCapExceeded,
            36,
            "DELAYED_FEE_CAP_EXCEEDED",
            None,
        ),
        (
            ApiError::from(BlockReadError::PrunedTxList(head_ref().hash)),
            37,
            "BLOCK_PRUNED",
            None,
        ),
        (
            ApiError::StopActionsRequired,
            38,
            "STOP_ACTIONS_REQUIRED",
            None,
        ),
        (
            ApiError::from(BlockReadError::MissingTxList(head_ref().hash)),
            -32603,
            "Internal error",
            None,
        ),
    ]
}

#[test]
fn missing_block_lists_identify_the_block_in_the_internal_reason() {
    let hash = head_ref().hash;
    for (error, detail) in [
        (
            BlockReadError::MissingTxList(hash),
            "has no stored transaction list",
        ),
        (
            BlockReadError::MissingReleaseList(hash),
            "of the current chain has no stored list of releases",
        ),
    ] {
        assert_eq!(
            ApiError::from(error),
            ApiError::Internal {
                reason: format!("block 0x{hash} {detail}")
            }
        );
    }
}

#[test]
fn every_error_has_its_code_its_name_and_its_data() {
    for (error, code, name, data) in errors() {
        assert_eq!(error.code(), code, "{error:?}");
        assert_eq!(error.name(), name, "{error:?}");
        assert_eq!(error.data(), data, "{error:?}");
        let object = ErrorObjectOwned::from(error.clone());
        assert_eq!(object.code(), code);
        assert_eq!(object.message(), name);
        let object_data = object
            .data()
            .map(|raw| serde_json::from_str::<Value>(raw.get()).unwrap());
        assert_eq!(object_data, data, "{error:?}");
    }
}

#[test]
fn no_two_reasons_share_a_code_and_none_is_a_code_json_rpc_reserves() {
    let mut codes: Vec<(i32, &str)> = errors()
        .into_iter()
        .map(|(_, code, name, _)| (code, name))
        .collect();
    codes.sort_unstable();
    codes.dedup();
    let distinct_codes: std::collections::BTreeSet<i32> =
        codes.iter().map(|(code, _)| *code).collect();
    assert_eq!(distinct_codes.len(), codes.len(), "{codes:?}");
    // JSON-RPC reserves -32768 to -32000; only the two errors it defines are of them.
    for (code, name) in codes {
        assert!(
            !(-32768..=-32000).contains(&code)
                || ["Internal error", "Invalid params"].contains(&name),
            "{name} has the reserved code {code}"
        );
    }
}
