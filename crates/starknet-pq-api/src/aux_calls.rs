//! The calls of the mining port (design §6.8): `createauxblock(address)` hands pool
//! software a block candidate that pays its address, and `submitauxblock(hash, auxpow)` takes
//! the proof of work for it. Their fields, byte orders and error codes are Namecoin's, with one field
//! of this port's own in the answer to `createauxblock`, the exact credit. Beside
//! them `help` ([`crate::help_call`]) tells a caller which methods the port serves, and
//! `getnetworkinfo` ([`crate::node_build`]) the node's build and connections.
//!
//! A hash is written and read as `uint256::GetHex` writes one: 64 hex digits of its bytes in
//! reversed order, without a prefix. The full target is the hex of its bytes, least
//! significant first, and `bits` the eight hex digits of the compact target. The address is
//! read as the API writes one: `0x` and 64 lowercase hex digits. The hash and the proof are
//! read in either case, as Bitcoin Core reads them.

use starknet_pq_pow::aux_pow::AUX_POW_CHAIN_ID;
use std::sync::Arc;

use serde_json::{Value, json};
use starknet_pq_ledger_core::UNIT_DECIMALS;
use starknet_pq_net::service::NodeHandle;
use starknet_pq_p2p::hash::{Address, BlockHash, DIGEST_BYTES, Digest};
use starknet_pq_p2p::node::{AddressCandidate, AuxProofRefusal, CandidateRefusal};
use starknet_pq_pow::mining_error_codes::{
    INVALID_ADDRESS, NO_WORK, TYPE_ERROR, UNDECODABLE_PROOF, UNKNOWN_BLOCK, WRONG_PARAMS,
};
use starknet_pq_pow::submitted_aux_pow::MAX_SUBMITTED_AUX_POW_BYTES;
use tracing::warn;

use crate::coinbase_value::{CreditPastCoinbaseValueError, EXACT_CREDIT_FIELD, coinbase_value};
use crate::help_call::{SERVED_METHODS, help};
use crate::hex_param::digest_from_hex;
use crate::mining_call::CallError;
use crate::mining_call_service::{CallFuture, MiningCalls, method_not_found};
use crate::mining_counters::{CalledMethod, MiningCounters, SubmissionOutcome};
use crate::node_build::{NodeBuild, network_info};

/// The node could not answer: its service stopped, or an invariant is broken, as by a
/// candidate that credits more than the answer can say (`RPC_INTERNAL_ERROR`).
const INTERNAL_ERROR: i32 = -32_603;

/// The name the answer to `createauxblock` gives the field of the full target. Pool
/// software reads one or the other: Dogecoin Core answers `target` unless it is told to
/// answer as Namecoin does, and Namecoin Core answers `_target`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TargetName {
    /// `target`, the name a port answers with unless it is told another.
    #[default]
    Target,
    /// `_target`.
    UnderscoreTarget,
}

impl TargetName {
    /// The field's name in the answer.
    pub const fn field(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::UnderscoreTarget => "_target",
        }
    }

    /// The name whose field is `field`; `None` for any other text.
    pub fn from_field(field: &str) -> Option<Self> {
        [Self::Target, Self::UnderscoreTarget]
            .into_iter()
            .find(|name| name.field() == field)
    }
}

/// The node and settings for the mining RPC.
pub struct AuxCalls {
    handle: NodeHandle,
    build: NodeBuild,
    target_name: TargetName,
    counters: Arc<MiningCounters>,
}

impl AuxCalls {
    /// Mining calls on the node of `handle`, with
    /// the full target of a candidate under `target_name`, counted in `counters`: each by
    /// its method, and each `submitauxblock` by its outcome.
    pub const fn new(
        handle: NodeHandle,
        build: NodeBuild,
        target_name: TargetName,
        counters: Arc<MiningCounters>,
    ) -> Self {
        Self {
            handle,
            build,
            target_name,
            counters,
        }
    }

    async fn get_network_info(&self, params: &[Value]) -> Result<Value, CallError> {
        let peer_counts = self
            .handle
            .peer_counts()
            .await
            .map_err(|_| service_stopped())?;
        network_info(&self.build, peer_counts, params)
    }

    async fn create_aux_block(&self, params: &[Value]) -> Result<Value, CallError> {
        let reward_address = reward_address_param(params)?;
        let candidate = self
            .handle
            .request_candidate(reward_address)
            .await
            .map_err(|_| service_stopped())?
            .map_err(candidate_refusal)?;
        aux_block(&candidate, self.target_name)
    }

    /// What became of the proof `submitauxblock` is called with.
    async fn submit_proof(&self, params: &[Value]) -> Result<SubmissionOutcome, CallError> {
        let (block_hash, aux_pow_bytes) = proof_params(params)?;
        let submitted = self
            .handle
            .submit_aux_proof(block_hash, aux_pow_bytes)
            .await
            .map_err(|_| service_stopped())?;
        proof_outcome(block_hash, submitted)
    }

    async fn submit_aux_block(&self, params: &[Value]) -> Result<Value, CallError> {
        let submission = self.submit_proof(params).await;
        let outcome = match &submission {
            Ok(outcome) => *outcome,
            Err(error) => refusal_outcome(error),
        };
        self.counters.count_submission(outcome);
        submission.map(|outcome| Value::Bool(outcome == SubmissionOutcome::Stored))
    }
}

impl MiningCalls for AuxCalls {
    fn call<'a>(&'a self, method: &'a str, params: Vec<Value>) -> CallFuture<'a> {
        Box::pin(async move {
            match method {
                "createauxblock" => {
                    self.counters.count_call(CalledMethod::CreateAuxBlock);
                    self.create_aux_block(&params).await
                }
                "submitauxblock" => {
                    self.counters.count_call(CalledMethod::SubmitAuxBlock);
                    self.submit_aux_block(&params).await
                }
                "help" => {
                    self.counters.count_call(CalledMethod::Help);
                    help(&SERVED_METHODS, &params)
                }
                "getnetworkinfo" => {
                    self.counters.count_call(CalledMethod::GetNetworkInfo);
                    self.get_network_info(&params).await
                }
                _ => {
                    self.counters.count_call(CalledMethod::Other);
                    Err(method_not_found())
                }
            }
        })
    }
}

/// The outcome that counts a `submitauxblock` answered `error`.
fn refusal_outcome(error: &CallError) -> SubmissionOutcome {
    match error.code {
        WRONG_PARAMS => SubmissionOutcome::WrongParams,
        TYPE_ERROR => SubmissionOutcome::WrongType,
        UNKNOWN_BLOCK => SubmissionOutcome::UnknownBlock,
        NO_WORK => SubmissionOutcome::Syncing,
        UNDECODABLE_PROOF => SubmissionOutcome::UndecodableProof,
        // The one other code the call answers, [`INTERNAL_ERROR`]; a metric's label, which
        // decides nothing.
        _ => SubmissionOutcome::Internal,
    }
}

fn service_stopped() -> CallError {
    CallError::new(INTERNAL_ERROR, "the node is stopping")
}

/// The parameters of a method that takes `NUM_PARAMS` strings.
fn string_params<'a, const NUM_PARAMS: usize>(
    params: &'a [Value],
    usage: &str,
) -> Result<[&'a str; NUM_PARAMS], CallError> {
    let params: &[Value; NUM_PARAMS] = params
        .try_into()
        .map_err(|_| CallError::new(WRONG_PARAMS, usage))?;
    let mut strings = [""; NUM_PARAMS];
    for (string, param) in strings.iter_mut().zip(params) {
        *string = param.as_str().ok_or_else(|| {
            CallError::new(TYPE_ERROR, format!("a parameter is not a string: {usage}"))
        })?;
    }
    Ok(strings)
}

/// The value of a hex digit of either case.
const fn hex_digit_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// The bytes `hex` encodes, without a prefix and in either case; `None` for an odd number of
/// digits, a character that is no hex digit, or more than `max_bytes` bytes, which is checked
/// before any digit is read.
fn bytes_from_bare_hex(hex: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let digits = hex.as_bytes();
    if !digits.len().is_multiple_of(2) || digits.len() / 2 > max_bytes {
        return None;
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[high, low]| Some((hex_digit_value(*high)? << 4) | hex_digit_value(*low)?))
        .collect()
}

/// The address `createauxblock` is called with.
///
/// # Errors
///
/// [`WRONG_PARAMS`] for another number of parameters than one, [`TYPE_ERROR`] for one that
/// is not a string, [`INVALID_ADDRESS`] for a string that is not an address.
fn reward_address_param(params: &[Value]) -> Result<Address, CallError> {
    let [address] = string_params::<1>(params, "createauxblock \"address\"")?;
    digest_from_hex(address).map(Address).map_err(|error| {
        CallError::new(
            INVALID_ADDRESS,
            format!("the address is not 0x and 64 lowercase hex digits: {error}"),
        )
    })
}

fn candidate_refusal(refusal: CandidateRefusal) -> CallError {
    match refusal {
        CandidateRefusal::NoTemplate => CallError::new(
            NO_WORK,
            "no block candidate: the node is syncing, produces no blocks, or its block \
             production is stopped",
        ),
        CandidateRefusal::IncomeOverflows => CallError::new(
            INTERNAL_ERROR,
            "the candidate's block reward and fees overflow",
        ),
    }
}

/// `digest` as `uint256::GetHex` writes it: the hex of its bytes in reversed order.
fn get_hex(digest: &Digest) -> String {
    let mut reversed_bytes = *digest.as_bytes();
    reversed_bytes.reverse();
    Digest(reversed_bytes).to_string()
}

/// The answer to `createauxblock` for `candidate`: Namecoin's
/// seven fields, the full target under `target_name`, and one of this port's own. Its
/// `coinbasevalue` is the candidate's credit in units of 10^-8 STRK, rounded down, a whole
/// number as pool software reads the field; [`EXACT_CREDIT_FIELD`] is the credit itself, in
/// base units, as a string of decimal digits.
///
/// # Errors
///
/// [`INTERNAL_ERROR`] for a broken invariant, a credit that `coinbasevalue` cannot say in
/// 64 bits ([`CreditPastCoinbaseValueError`]).
fn aux_block(candidate: &AddressCandidate, target_name: TargetName) -> Result<Value, CallError> {
    let coinbase_value = coinbase_value(candidate.credit, UNIT_DECIMALS).map_err(
        |past: CreditPastCoinbaseValueError| CallError::new(INTERNAL_ERROR, past.to_string()),
    )?;
    let difficulty_target = candidate.header.difficulty_target;
    let mut answer = json!({
        "hash": get_hex(&candidate.block_hash.0),
        "chainid": AUX_POW_CHAIN_ID.0,
        "previousblockhash": get_hex(&candidate.header.parent_hash.0),
        "coinbasevalue": coinbase_value,
        EXACT_CREDIT_FIELD: candidate.credit.to_string(),
        "bits": difficulty_target.to_string(),
        "height": candidate.height.0,
    });
    // Least significant byte first, as a hash is written.
    let full_target = get_hex(&Digest(difficulty_target.full().to_be_bytes()));
    answer
        .as_object_mut()
        .expect("the answer is written as an object above")
        .insert(target_name.field().to_string(), Value::String(full_target));
    Ok(answer)
}

/// The block hash and the proof `submitauxblock` is called with.
///
/// # Errors
///
/// [`WRONG_PARAMS`] for another number of parameters than two, [`TYPE_ERROR`] for one that
/// is not a string, [`UNKNOWN_BLOCK`] for a hash that is not 64 hex digits, and
/// [`UNDECODABLE_PROOF`] for a proof that is not hex or is longer than
/// [`MAX_SUBMITTED_AUX_POW_BYTES`].
fn proof_params(params: &[Value]) -> Result<(BlockHash, Vec<u8>), CallError> {
    let [hash, aux_pow] = string_params::<2>(params, "submitauxblock \"hash\" \"auxpow\"")?;
    let mut hash_bytes: [u8; DIGEST_BYTES] = bytes_from_bare_hex(hash, DIGEST_BYTES)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| CallError::new(UNKNOWN_BLOCK, "the hash is not 64 hex digits"))?;
    hash_bytes.reverse();
    let aux_pow_bytes =
        bytes_from_bare_hex(aux_pow, MAX_SUBMITTED_AUX_POW_BYTES).ok_or_else(|| {
            CallError::new(
                UNDECODABLE_PROOF,
                format!("the proof is not hex of at most {MAX_SUBMITTED_AUX_POW_BYTES} bytes"),
            )
        })?;
    Ok((BlockHash(Digest(hash_bytes)), aux_pow_bytes))
}

/// What became of a `submitauxblock` for the candidate `block_hash`, from what the node made
/// of the proof. The call answers `true` for [`SubmissionOutcome::Stored`], when the block
/// is the new head, and `false` for the others: the proof fails, or passes and the block did
/// not become the head, which is logged here since the caller is told no reason.
///
/// # Errors
///
/// [`NO_WORK`] while production waits for a sync, [`UNKNOWN_BLOCK`] for a hash of no
/// candidate the producer holds, [`UNDECODABLE_PROOF`] for bytes that are not one proof.
fn proof_outcome(
    block_hash: BlockHash,
    submitted: Result<BlockHash, AuxProofRefusal>,
) -> Result<SubmissionOutcome, CallError> {
    match submitted {
        Ok(_stored) => Ok(SubmissionOutcome::Stored),
        Err(AuxProofRefusal::Syncing) => Err(CallError::new(
            NO_WORK,
            "the node is syncing and takes no proof",
        )),
        Err(AuxProofRefusal::UnknownCandidate) => Err(CallError::new(
            UNKNOWN_BLOCK,
            "no candidate of this hash on the current head",
        )),
        Err(AuxProofRefusal::Undecodable(error)) => Err(CallError::new(
            UNDECODABLE_PROOF,
            format!("the proof does not decode: {error}"),
        )),
        Err(AuxProofRefusal::ProofFails(error)) => {
            warn!(target: "api", %block_hash, %error, "a submitted proof fails its check");
            Ok(SubmissionOutcome::ProofFails)
        }
        Err(refusal @ (AuxProofRefusal::TransactionGone | AuxProofRefusal::NotConnected)) => {
            warn!(
                target: "api",
                %block_hash,
                ?refusal,
                "a submitted proof passes, and its block did not become the head"
            );
            Ok(if matches!(refusal, AuxProofRefusal::TransactionGone) {
                SubmissionOutcome::TransactionGone
            } else {
                SubmissionOutcome::NotConnected
            })
        }
    }
}

#[cfg(test)]
#[path = "aux_calls_test.rs"]
mod aux_calls_test;
