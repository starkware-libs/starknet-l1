//! The methods of the API, on a node's handle.

use std::io;
use std::sync::Arc;
use std::time::Instant;

use jsonrpsee::RpcModule;
use jsonrpsee::core::RegisterMethodError;
use jsonrpsee::types::{ErrorObjectOwned, Params};
use serde::Serialize;
use starknet_pq_ledger_core::{
    AlertTransitionError, DecodeError, PolicyAction, PolicyChangeError, PreparationError,
    RoleListError, SignaturePosition, SignerError, TransactionDecodeError, TxBodyError,
};
use starknet_pq_net::service::{BlockParts, NodeHandle};
use starknet_pq_p2p::hash::TxHash;
use starknet_pq_p2p::node::{Refusal, SubmitOutcome};
use starknet_pq_p2p::storage::ChainHead;
use starknet_pq_p2p::transaction::{MAX_TRANSACTION_BYTES, Transaction};
use starknet_pq_p2p::tx_execution::TxFailure;
use starknet_pq_p2p::upgrades::Upgrades;
use tokio::sync::Semaphore;
use tracing::debug;

use crate::api_counters::{ApiCounters, ApiMethod, SubmitAnswer};
use crate::api_error::{ApiError, Role};
use crate::api_server::concurrency_limit;
use crate::hex_param::{DigestParam, from_hex};
use crate::method_params::{
    AccountParams, BlockParams, ForkParams, NoParams, StatusParams, SubmitParams,
};
use crate::method_results::{
    AccountResult, BlockResult, ForksResult, HeadResult, StatusName, SubmitResult, TxStatusResult,
};
use crate::network_info::{NetworkInfo, NetworkResult};

/// The network's parameters and the build.
pub const GET_NETWORK: &str = "spq_getNetwork";
/// The canonical head.
pub(crate) const GET_HEAD: &str = "spq_getHead";
/// The current chain and competing blocks at one head.
pub(crate) const GET_FORKS: &str = "spq_getForks";
/// An account's record and policy state at one head.
pub const GET_ACCOUNT: &str = "spq_getAccount";
/// Hands the node a transaction.
pub const SUBMIT_TRANSACTION: &str = "spq_submitTransaction";
/// Where the node holds a transaction.
pub const GET_TRANSACTION_STATUS: &str = "spq_getTransactionStatus";
/// A stored block's header and transaction list.
pub(crate) const GET_BLOCK: &str = "spq_getBlock";

/// What every method works on.
pub struct ApiContext {
    node: NodeHandle,
    network: NetworkInfo,
    upgrades: Upgrades,
    /// One permit per signature being verified: a submission waits for one, so submissions
    /// cannot take every core.
    signature_checks: Arc<Semaphore>,
    counters: Arc<ApiCounters>,
}

/// The API's methods on `node`, answering `spq_getNetwork` with `network` and the rules of the
/// next block under `upgrades`, the node's own, and verifying at most `max_signature_checks`
/// submitted signatures at once. The calls are counted in `counters`.
///
/// # Errors
///
/// The signature check limit is invalid or a method name is registered twice.
pub fn rpc_module(
    node: NodeHandle,
    network: NetworkInfo,
    upgrades: Upgrades,
    max_signature_checks: usize,
    counters: Arc<ApiCounters>,
) -> io::Result<RpcModule<ApiContext>> {
    let mut module = RpcModule::new(ApiContext {
        node,
        network,
        upgrades,
        signature_checks: Arc::new(concurrency_limit(
            "max_signature_checks",
            max_signature_checks,
        )?),
        counters,
    });
    register_methods(&mut module).map_err(io::Error::other)?;
    Ok(module)
}

fn register_methods(module: &mut RpcModule<ApiContext>) -> Result<(), RegisterMethodError> {
    register_method(
        module,
        ApiMethod::GetNetwork,
        |context, params| async move {
            params.parse::<Option<NoParams>>()?;
            Ok(get_network(&context).await?)
        },
    )?;
    register_method(module, ApiMethod::GetHead, |context, params| async move {
        params.parse::<Option<NoParams>>()?;
        Ok(get_head(&context).await?)
    })?;
    register_method(module, ApiMethod::GetForks, |context, params| async move {
        let range = params.parse::<ForkParams>()?.range;
        let forks = context.node.forks(range).await.map_err(ApiError::from)?;
        Ok(ForksResult::from(forks))
    })?;
    register_method(
        module,
        ApiMethod::GetAccount,
        |context, params| async move {
            let params = params.parse::<AccountParams>()?;
            Ok(get_account(&context, params).await?)
        },
    )?;
    register_method(
        module,
        ApiMethod::SubmitTransaction,
        |context, params| async move {
            let submitted = submit_transaction(&context, &params).await;
            context.counters.count_submission(match &submitted {
                Ok(result) => SubmitAnswer::from(result.status),
                Err(error) => SubmitAnswer::from(error),
            });
            Ok(submitted?)
        },
    )?;
    register_method(
        module,
        ApiMethod::GetTransactionStatus,
        |context, params| async move {
            let params = params.parse::<StatusParams>()?;
            Ok(get_transaction_status(&context, params).await?)
        },
    )?;
    register_method(module, ApiMethod::GetBlock, |context, params| async move {
        let params = params.parse::<BlockParams>()?;
        Ok(get_block(&context, params).await?)
    })
}

/// Registers `method`, answered by `answer`, with the time each call takes counted. The count
/// is here and not in a layer in front of the methods, which does not see the calls of a batch
/// one by one.
fn register_method<Answer, Answering, Answered>(
    module: &mut RpcModule<ApiContext>,
    method: ApiMethod,
    answer: Answer,
) -> Result<(), RegisterMethodError>
where
    Answer: Fn(Arc<ApiContext>, Params<'static>) -> Answering + Clone + Send + Sync + 'static,
    Answering: Future<Output = Result<Answered, ErrorObjectOwned>> + Send + 'static,
    Answered: Serialize + Clone + Send + 'static,
{
    module.register_async_method(method.name(), move |params, context, _| {
        let started = Instant::now();
        let answering = answer(Arc::clone(&context), params);
        async move {
            let answered = answering.await;
            context.counters.count_call(method, started.elapsed());
            answered
        }
    })?;
    Ok(())
}

/// Fails a read pinned to `at` when it was made at another head.
fn check_pinned(at: Option<DigestParam>, head: ChainHead) -> Result<(), ApiError> {
    match at {
        Some(at) if at.block_hash() != head.hash => Err(ApiError::HeadMoved { head: head.into() }),
        _ => Ok(()),
    }
}

async fn get_network(context: &ApiContext) -> Result<NetworkResult, ApiError> {
    let next_height = context.node.head().await?.next_height();
    Ok(NetworkResult {
        info: context.network.clone(),
        unsafe_schemes: context.upgrades.at(next_height).unsafe_schemes,
    })
}

async fn get_head(context: &ApiContext) -> Result<HeadResult, ApiError> {
    // The head's header is always in the node's index; without it the node is not sound.
    let head = context
        .node
        .head_with_header()
        .await?
        .ok_or_else(|| ApiError::Internal {
            reason: "the head header is missing".to_owned(),
        })?;
    Ok(head.into())
}

async fn get_account(
    context: &ApiContext,
    params: AccountParams,
) -> Result<AccountResult, ApiError> {
    let address = params.address.address();
    let account = context
        .node
        .account_at_head(address, params.include_watcher_delay_level)
        .await?;
    check_pinned(params.at, account.head)?;
    Ok(AccountResult::new(address, &account))
}

async fn get_transaction_status(
    context: &ApiContext,
    params: StatusParams,
) -> Result<TxStatusResult, ApiError> {
    let tx_hash = params.hash.tx_hash();
    let status = context.node.tx_status(tx_hash).await?;
    check_pinned(params.at, status.head)?;
    TxStatusResult::new(tx_hash, status)
}

async fn get_block(
    context: &ApiContext,
    params: BlockParams,
) -> Result<Option<BlockResult>, ApiError> {
    let parts = BlockParts {
        bodies: params.bodies,
        releases: params.releases,
        raw: params.raw,
    };
    let block = context
        .node
        .block_contents(params.block_id.0, parts)
        .await?;
    let Some(block) = block else {
        return Ok(None);
    };
    let result = BlockResult::new(&block, parts);
    if !params.raw {
        return Ok(Some(result));
    }
    let aux_pow = context.node.aux_pow(block.hash).await?;
    result.with_raw(&block, aux_pow.as_ref()).map(Some)
}

fn refusal_error(refusal: Refusal, action: PolicyAction) -> ApiError {
    match refusal {
        Refusal::NonceTooLow { expected_nonce } => ApiError::NonceTooLow { expected_nonce },
        Refusal::NonceTooHigh { expected_nonce } => ApiError::NonceTooHigh { expected_nonce },
        Refusal::ReplacementNotAllowed { pool_tx_hash } => {
            ApiError::ReplacementNotAllowed { pool_tx_hash }
        }
        Refusal::ReplacementUnderpriced { pool_tx_hash } => {
            ApiError::ReplacementUnderpriced { pool_tx_hash }
        }
        Refusal::InsufficientFunds => ApiError::InsufficientFunds,
        Refusal::PoolFull => ApiError::PoolFull,
        Refusal::RuleNotMet(failure) => rule_error(action, failure),
    }
}

fn sender_role(action: PolicyAction) -> Role {
    match action {
        PolicyAction::Alert => Role::Watcher,
        _ => Role::Owner,
    }
}

fn location(action: PolicyAction, position: SignaturePosition) -> (Role, usize) {
    match position {
        SignaturePosition::Sender(index) => (sender_role(action), index),
        SignaturePosition::Guardian(index) => (Role::Guardian, index),
    }
}

fn signature_error(action: PolicyAction, error: RoleListError) -> ApiError {
    match error {
        RoleListError::DuplicateSigner(position) => {
            let (role, signature_index) = location(action, position);
            ApiError::DuplicateSigner {
                role,
                signature_index,
            }
        }
        RoleListError::InvalidOrder(position) => {
            let (role, signature_index) = location(action, position);
            ApiError::InvalidSignatureOrder {
                role,
                signature_index,
            }
        }
        RoleListError::InvalidSignature(position) => {
            let (role, signature_index) = location(action, position);
            ApiError::InvalidSignature {
                role,
                signature_index,
            }
        }
        RoleListError::DisabledScheme(position) => {
            let (role, signature_index) = location(action, position);
            ApiError::WrongSignatureScheme {
                role,
                signature_index,
            }
        }
    }
}

fn signer_error(action: PolicyAction, error: SignerError) -> ApiError {
    match error {
        SignerError::MissingTriplet { .. } => ApiError::InvalidTripletIndex,
        SignerError::WatcherDisabled => ApiError::RoleDisabled {
            role: Role::Watcher,
        },
        SignerError::WrongGuardian | SignerError::GuardianDisabled => ApiError::RoleDisabled {
            role: Role::Guardian,
        },
        SignerError::SenderCount { expected, actual } => ApiError::SignatureCountMismatch {
            role: sender_role(action),
            expected,
            actual,
        },
        SignerError::GuardianCount { expected, actual } => ApiError::SignatureCountMismatch {
            role: Role::Guardian,
            expected,
            actual,
        },
        SignerError::UnauthorizedKey(position) => {
            let (role, signature_index) = location(action, position);
            ApiError::UnauthorizedKey {
                role,
                signature_index,
            }
        }
        SignerError::RepeatedKey(position) => {
            signature_error(action, RoleListError::DuplicateSigner(position))
        }
        SignerError::WrongScheme(position) => {
            signature_error(action, RoleListError::DisabledScheme(position))
        }
    }
}

fn rule_error(action: PolicyAction, failure: TxFailure) -> ApiError {
    match failure {
        TxFailure::PriceBelowMinimum => ApiError::PriceBelowMinimum,
        TxFailure::Body(TxBodyError::ZeroTransferAmount) => ApiError::ZeroTransferAmount,
        TxFailure::Body(TxBodyError::SelfTransfer) => ApiError::SelfTransfer,
        TxFailure::Body(TxBodyError::DuplicateRecipient) => ApiError::DuplicateRecipient,
        TxFailure::Body(TxBodyError::InvalidRecipientOrder) => ApiError::InvalidRecipientOrder,
        TxFailure::Body(TxBodyError::InvalidAlertLevel) => ApiError::InvalidAlertLevel,
        TxFailure::Body(TxBodyError::InvalidPolicy(_)) => ApiError::InvalidAccountPolicy,
        TxFailure::PriceAboveMaximum => ApiError::PriceAboveMaximum,
        TxFailure::Preparation(PreparationError::Signers(error)) => signer_error(action, error),
        TxFailure::Preparation(PreparationError::PendingChange) => ApiError::TransferBlocked,
        TxFailure::Preparation(PreparationError::ChangePolicy(
            PolicyChangeError::LongerDelay { .. },
        )) => ApiError::ChangeDelayLongerThanPending,
        TxFailure::Preparation(PreparationError::ChangePolicy(PolicyChangeError::TooEarly {
            allowed_at,
        })) => ApiError::ChangeReplacementTooEarly {
            replacement_allowed_at: allowed_at,
        },
        TxFailure::Preparation(PreparationError::Alert(AlertTransitionError::Unchanged {
            ..
        })) => ApiError::AlertLevelUnchanged,
        TxFailure::Preparation(PreparationError::Alert(AlertTransitionError::TooEarly {
            lowering_allowed_at,
        })) => ApiError::AlertLoweringTooEarly {
            lowering_allowed_at,
        },
        TxFailure::Overflow
        | TxFailure::Preparation(
            PreparationError::AmountOverflow
            | PreparationError::ChangePolicy(PolicyChangeError::CancelCountOverflow),
        ) => ApiError::ArithmeticOverflow,
        TxFailure::Balance => ApiError::InsufficientFunds,
        TxFailure::DelayedFeeCapExceeded => ApiError::DelayedFeeCapExceeded,
        TxFailure::Preparation(_)
        | TxFailure::Nonce { .. }
        | TxFailure::TimestampPastBound { .. }
        | TxFailure::BrokenInvariant(_)
        | TxFailure::DisabledScheme => ApiError::Internal {
            reason: format!("unexpected submission error {failure:?}"),
        },
    }
}

async fn submit_transaction(
    context: &ApiContext,
    params: &Params<'static>,
) -> Result<SubmitResult, ApiError> {
    let params = params.parse::<SubmitParams>().map_err(|error| {
        debug!(target: "api", ?error, "invalid submission parameters");
        ApiError::InvalidParams
    })?;
    let bytes = from_hex(&params.transaction, MAX_TRANSACTION_BYTES).map_err(|error| {
        debug!(target: "api", %error, "invalid transaction hex");
        ApiError::InvalidParams
    })?;
    let transaction = Transaction::decode_exact(&bytes).map_err(|error| {
        debug!(target: "api", %error, "malformed transaction");
        match error {
            TransactionDecodeError::InvalidSignatures { action, error } => {
                signature_error(action, error)
            }
            TransactionDecodeError::Encoding(DecodeError::Invalid {
                type_name: "AccountPolicy" | "LogicalKey" | "Triplet",
                ..
            }) => ApiError::InvalidAccountPolicy,
            TransactionDecodeError::Encoding(_) => ApiError::MalformedTransaction,
        }
    })?;
    let sender = transaction.body.sender;
    let action = transaction.body.action.policy_action();
    let chain_id = context.network.chain_id;
    let rules = context.node.admission_rules();
    rules
        .check_body(&transaction.body)
        .map_err(|error| rule_error(action, error))?;
    // A scheme the network does not accept is named here, with the signature that uses it,
    // before the node's checks, which would refuse it without saying which signature.
    transaction
        .authorization
        .check_schemes(rules.signature_schemes)
        .map_err(|error| signature_error(action, error))?;
    let tx_hash = transaction.tx_hash(chain_id);
    // Admission's checks before the authorization (design §4.4 steps 2 and 4) come first, as
    // the node orders them: they read a few rows in one turn of the service loop, where a
    // signature check takes a permit. A transaction the state refuses, such as one from an
    // account that cannot pay, is answered without verifying its signatures.
    if let Some(outcome) = context
        .node
        .outcome_before_authorization(transaction.clone())
        .await?
    {
        return submit_result(tx_hash, action, outcome);
    }
    // The signature is verified here, off the node's service loop, so one that does not verify
    // never takes the loop's time. The node verifies again what it is handed, as it does a
    // transaction from a peer.
    let permit = Arc::clone(&context.signature_checks)
        .acquire_owned()
        .await
        .map_err(|_| ApiError::Internal {
            reason: "signature checks are closed".to_owned(),
        })?;
    let (transaction, verifies) = tokio::task::spawn_blocking(move || {
        let verifies = transaction
            .authorization
            .verify_signatures(&tx_hash, rules.signature_schemes);
        drop(permit);
        (transaction, verifies)
    })
    .await
    .map_err(|error| ApiError::Internal {
        reason: format!("signature verification task failed: {error}"),
    })?;
    verifies.map_err(|error| signature_error(action, error))?;
    let outcome = context.node.submit_transaction(transaction).await?;
    // Here alone: the answers above come before the signatures are looked at, so counting
    // their senders would let a caller make senders up.
    if outcome == SubmitOutcome::Pool {
        context.counters.count_sender(sender, Instant::now());
    }
    submit_result(tx_hash, action, outcome)
}

fn submit_result(
    tx_hash: TxHash,
    action: PolicyAction,
    outcome: SubmitOutcome,
) -> Result<SubmitResult, ApiError> {
    let status = match outcome {
        SubmitOutcome::Pool => StatusName::Pool,
        SubmitOutcome::AlreadyIncluded => StatusName::Included,
        SubmitOutcome::Refused(refusal) => return Err(refusal_error(refusal, action)),
        SubmitOutcome::InvalidSignature => {
            return Err(ApiError::Internal {
                reason: "the node rejected a signature that passed native verification".to_owned(),
            });
        }
        SubmitOutcome::NeverIncludable(failure) => return Err(rule_error(action, failure)),
    };
    Ok(SubmitResult::new(tx_hash, status))
}

#[cfg(test)]
#[path = "rpc_methods_test.rs"]
mod rpc_methods_test;
