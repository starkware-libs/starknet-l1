//! The API's errors. A transaction the node refuses is an error with a code of its own, so a
//! wallet acts on the code and never on the words.

use jsonrpsee::types::ErrorObjectOwned;
use jsonrpsee::types::error::{
    INTERNAL_ERROR_CODE, INTERNAL_ERROR_MSG, INVALID_PARAMS_CODE, INVALID_PARAMS_MSG,
};
use serde_json::{Value, json};
use starknet_pq_ledger_core::Nonce;
use starknet_pq_net::service::{BlockReadError, ServiceStopped};
use starknet_pq_p2p::hash::TxHash;
use tracing::error;

use crate::decimal_u64::DecimalU64;
use crate::method_results::HeadRef;

/// The account role whose authorization failed. Signature indices start at zero within each role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The sender approving a transfer or policy change.
    Owner,
    /// The account named by the sender to co-sign or recover it.
    Guardian,
    /// The account signing an alert about its own level.
    Watcher,
}

/// A JSON-RPC failure. Clients branch on the code and use the optional data for details.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// The parameters are not those of the method.
    InvalidParams,
    /// The submitted bytes do not decode to one complete transaction.
    MalformedTransaction,
    /// A signature does not verify over the network-bound transaction hash.
    InvalidSignature { role: Role, signature_index: usize },
    /// A role counts the same key more than once.
    DuplicateSigner { role: Role, signature_index: usize },
    /// The signing keys for a role are out of canonical order.
    InvalidSignatureOrder { role: Role, signature_index: usize },
    /// The number of signatures differs from the count required for this role.
    SignatureCountMismatch {
        role: Role,
        expected: u8,
        actual: usize,
    },
    /// The key does not belong to the account authorizing this role.
    UnauthorizedKey { role: Role, signature_index: usize },
    /// The key signs with its other slot in the next block.
    WrongSignatureScheme { role: Role, signature_index: usize },
    /// The policy does not permit this account to act in the requested role.
    RoleDisabled { role: Role },
    /// The active policy has no row at the selected index for this action.
    InvalidTripletIndex,
    /// The account has already used this nonce.
    NonceTooLow { expected_nonce: Nonce },
    /// The nonce exceeds the next one the account can use.
    NonceTooHigh { expected_nonce: Nonce },
    /// The balance cannot cover the maximum fee and any principal due immediately.
    InsufficientFunds,
    /// This fee and those of the sender's waiting transfers exceed its policy's `delayed_fee_cap`.
    DelayedFeeCapExceeded,
    /// The bid exceeds the maximum for transfers and policy changes.
    PriceAboveMaximum,
    /// A transaction calculation exceeds its numeric range.
    ArithmeticOverflow,
    /// At least one recipient would receive zero.
    ZeroTransferAmount,
    /// A pending change that cancels transfers prevents outgoing ones.
    TransferBlocked,
    /// The proposed account policy violates a policy rule.
    InvalidAccountPolicy,
    /// The proposed change has a longer base delay than the pending change.
    ChangeDelayLongerThanPending,
    /// An equal-delay replacement must wait until the given Unix second.
    ChangeReplacementTooEarly { replacement_allowed_at: u64 },
    /// The pending change stops actions, and the proposed replacement does not.
    StopActionsRequired,
    /// The delay tag is outside the permitted alert levels.
    InvalidAlertLevel,
    /// The requested level already applies, including a clear when no alert is active.
    AlertLevelUnchanged,
    /// The current level cannot be lowered or cleared before the given Unix second.
    AlertLoweringTooEarly { lowering_allowed_at: u64 },
    /// The transaction cannot enter the pool under its capacity and admission limits.
    PoolFull,
    /// The bid falls short of the price increase required to replace a pooled transaction.
    ReplacementUnderpriced { pool_tx_hash: TxHash },
    /// The competing action or delay has precedence under the pool replacement rules.
    ReplacementNotAllowed { pool_tx_hash: TxHash },
    /// The requested head no longer matches the current chain head.
    HeadMoved { head: HeadRef },
    /// A payment names its own sender.
    SelfTransfer,
    /// Two consecutive entries name the same recipient.
    DuplicateRecipient,
    /// The recipient addresses decrease at some position.
    InvalidRecipientOrder,
    /// No block on the network can include a transaction at this price.
    PriceBelowMinimum,
    /// The method is served on another path, `path` ([`crate::path_rules`]).
    WrongPath { path: &'static str },
    /// A batch on the submission path, which takes one call per request.
    SubmissionBatch,
    /// The node no longer holds the block's transactions: the block is past what the node
    /// keeps. A node that keeps every block has them.
    BlockPruned,
    /// An internal failure. Its reason is logged locally and omitted from the response.
    Internal { reason: String },
}

impl ApiError {
    /// Numeric JSON-RPC error code.
    pub const fn code(&self) -> i32 {
        match self {
            Self::InvalidParams => INVALID_PARAMS_CODE,
            Self::MalformedTransaction => 1,
            Self::InvalidSignature { .. } => 2,
            Self::DuplicateSigner { .. } => 3,
            Self::InvalidSignatureOrder { .. } => 4,
            Self::SignatureCountMismatch { .. } => 5,
            Self::UnauthorizedKey { .. } => 6,
            Self::WrongSignatureScheme { .. } => 7,
            Self::RoleDisabled { .. } => 8,
            Self::InvalidTripletIndex => 9,
            Self::NonceTooLow { .. } => 10,
            Self::NonceTooHigh { .. } => 11,
            Self::InsufficientFunds => 12,
            Self::PriceAboveMaximum => 13,
            Self::ArithmeticOverflow => 14,
            Self::ZeroTransferAmount => 16,
            Self::TransferBlocked => 17,
            Self::InvalidAccountPolicy => 18,
            Self::ChangeDelayLongerThanPending => 19,
            Self::ChangeReplacementTooEarly { .. } => 20,
            Self::InvalidAlertLevel => 21,
            Self::AlertLevelUnchanged => 22,
            Self::AlertLoweringTooEarly { .. } => 23,
            Self::PoolFull => 24,
            Self::ReplacementUnderpriced { .. } => 26,
            Self::ReplacementNotAllowed { .. } => 27,
            Self::HeadMoved { .. } => 28,
            Self::SelfTransfer => 29,
            Self::DuplicateRecipient => 30,
            Self::InvalidRecipientOrder => 31,
            Self::PriceBelowMinimum => 33,
            Self::WrongPath { .. } => 34,
            Self::SubmissionBatch => 35,
            Self::DelayedFeeCapExceeded => 36,
            Self::BlockPruned => 37,
            Self::StopActionsRequired => 38,
            Self::Internal { .. } => INTERNAL_ERROR_CODE,
        }
    }
    /// Error name sent in the JSON-RPC message field.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::InvalidParams => INVALID_PARAMS_MSG,
            Self::MalformedTransaction => "MALFORMED_TRANSACTION",
            Self::InvalidSignature { .. } => "INVALID_SIGNATURE",
            Self::DuplicateSigner { .. } => "DUPLICATE_SIGNER",
            Self::InvalidSignatureOrder { .. } => "INVALID_SIGNATURE_ORDER",
            Self::SignatureCountMismatch { .. } => "SIGNATURE_COUNT_MISMATCH",
            Self::UnauthorizedKey { .. } => "UNAUTHORIZED_KEY",
            Self::WrongSignatureScheme { .. } => "WRONG_SIGNATURE_SCHEME",
            Self::RoleDisabled { .. } => "ROLE_DISABLED",
            Self::InvalidTripletIndex => "INVALID_TRIPLET_INDEX",
            Self::NonceTooLow { .. } => "NONCE_TOO_LOW",
            Self::NonceTooHigh { .. } => "NONCE_TOO_HIGH",
            Self::InsufficientFunds => "INSUFFICIENT_FUNDS",
            Self::PriceAboveMaximum => "PRICE_ABOVE_MAXIMUM",
            Self::ArithmeticOverflow => "ARITHMETIC_OVERFLOW",
            Self::ZeroTransferAmount => "ZERO_TRANSFER_AMOUNT",
            Self::TransferBlocked => "TRANSFER_BLOCKED",
            Self::InvalidAccountPolicy => "INVALID_ACCOUNT_POLICY",
            Self::ChangeDelayLongerThanPending => "CHANGE_DELAY_LONGER_THAN_PENDING",
            Self::ChangeReplacementTooEarly { .. } => "CHANGE_REPLACEMENT_TOO_EARLY",
            Self::InvalidAlertLevel => "INVALID_ALERT_LEVEL",
            Self::AlertLevelUnchanged => "ALERT_LEVEL_UNCHANGED",
            Self::AlertLoweringTooEarly { .. } => "ALERT_LOWERING_TOO_EARLY",
            Self::PoolFull => "POOL_FULL",
            Self::ReplacementUnderpriced { .. } => "REPLACEMENT_UNDERPRICED",
            Self::ReplacementNotAllowed { .. } => "REPLACEMENT_NOT_ALLOWED",
            Self::HeadMoved { .. } => "HEAD_MOVED",
            Self::SelfTransfer => "SELF_TRANSFER",
            Self::DuplicateRecipient => "DUPLICATE_RECIPIENT",
            Self::InvalidRecipientOrder => "INVALID_RECIPIENT_ORDER",
            Self::PriceBelowMinimum => "PRICE_BELOW_MINIMUM",
            Self::WrongPath { .. } => "WRONG_PATH",
            Self::SubmissionBatch => "SUBMISSION_BATCH",
            Self::DelayedFeeCapExceeded => "DELAYED_FEE_CAP_EXCEEDED",
            Self::BlockPruned => "BLOCK_PRUNED",
            Self::StopActionsRequired => "STOP_ACTIONS_REQUIRED",
            Self::Internal { .. } => INTERNAL_ERROR_MSG,
        }
    }
    /// Structured error details. A fieldless failure omits the data member.
    pub fn data(&self) -> Option<Value> {
        match self {
            Self::InvalidSignature {
                role,
                signature_index,
            }
            | Self::DuplicateSigner {
                role,
                signature_index,
            }
            | Self::InvalidSignatureOrder {
                role,
                signature_index,
            }
            | Self::UnauthorizedKey {
                role,
                signature_index,
            }
            | Self::WrongSignatureScheme {
                role,
                signature_index,
            } => Some(json!({"role":role,"signature_index":signature_index})),
            Self::SignatureCountMismatch {
                role,
                expected,
                actual,
            } => Some(json!({"role":role,"expected":expected,"actual":actual})),
            Self::RoleDisabled { role } => Some(json!({"role":role})),
            Self::NonceTooLow { expected_nonce } | Self::NonceTooHigh { expected_nonce } => {
                Some(json!({"expected_nonce":expected_nonce}))
            }
            Self::ChangeReplacementTooEarly {
                replacement_allowed_at,
            } => Some(json!({"replacement_allowed_at":DecimalU64(*replacement_allowed_at)})),
            Self::AlertLoweringTooEarly {
                lowering_allowed_at,
            } => Some(json!({"lowering_allowed_at":DecimalU64(*lowering_allowed_at)})),
            Self::ReplacementUnderpriced { pool_tx_hash }
            | Self::ReplacementNotAllowed { pool_tx_hash } => {
                Some(json!({"pool_tx_hash":pool_tx_hash}))
            }
            Self::HeadMoved { head } => Some(json!({"head":head})),
            Self::WrongPath { path } => Some(json!({"path":path})),
            Self::InvalidParams
            | Self::MalformedTransaction
            | Self::InvalidTripletIndex
            | Self::InsufficientFunds
            | Self::DelayedFeeCapExceeded
            | Self::ArithmeticOverflow
            | Self::ZeroTransferAmount
            | Self::SelfTransfer
            | Self::DuplicateRecipient
            | Self::InvalidRecipientOrder
            | Self::PriceAboveMaximum
            | Self::PriceBelowMinimum
            | Self::TransferBlocked
            | Self::InvalidAccountPolicy
            | Self::ChangeDelayLongerThanPending
            | Self::StopActionsRequired
            | Self::InvalidAlertLevel
            | Self::AlertLevelUnchanged
            | Self::PoolFull
            | Self::SubmissionBatch
            | Self::BlockPruned
            | Self::Internal { .. } => None,
        }
    }
}

impl From<BlockReadError> for ApiError {
    fn from(error: BlockReadError) -> Self {
        match error {
            // The node's own choice, not a failure: a caller asks a node that keeps the block.
            BlockReadError::PrunedTxList(_) => Self::BlockPruned,
            BlockReadError::ServiceStopped
            | BlockReadError::MissingTxList(_)
            | BlockReadError::MissingReleaseList(_) => Self::Internal {
                reason: error.to_string(),
            },
        }
    }
}

impl From<ServiceStopped> for ApiError {
    fn from(error: ServiceStopped) -> Self {
        Self::Internal {
            reason: error.to_string(),
        }
    }
}

impl From<ApiError> for ErrorObjectOwned {
    fn from(error: ApiError) -> Self {
        if let ApiError::Internal { reason } = &error {
            error!(target: "api", %reason, "internal RPC error");
        }
        Self::owned(error.code(), error.name(), error.data())
    }
}

#[cfg(test)]
#[path = "api_error_test.rs"]
mod api_error_test;
