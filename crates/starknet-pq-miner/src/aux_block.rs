//! The work a producer hands out: the answer to `createauxblock`, with the seven fields
//! merge-mined chains since Namecoin answer with, each parsed into its type. The answer comes
//! over a socket, so every field is checked and nothing is assumed of it.
//!
//! Byte orders are Namecoin's. A hash is written as `uint256::GetHex` writes it: 64 lowercase
//! hex digits of the hash's bytes in reversed order. The full target is written as the hex of
//! the 256-bit number's bytes, least significant byte first. `bits` is the eight hex digits of
//! the compact target. No hex string of the answer has a prefix.

use core::fmt;

use serde_json::{Map, Value};
use starknet_pq_pow::aux_pow::ChainId;
use starknet_pq_pow::compact_target::{CompactTarget, CompactTargetError, FullTarget};
use starknet_pq_primitives::{BlockHash, DIGEST_BYTES, Digest, Height, lower_hex_digit_value};

/// The answer to `createauxblock`: a block candidate to commit to and what the producer says
/// of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxBlock {
    /// `hash`: the candidate's block hash, which the proof commits to.
    pub block_hash: BlockHash,
    /// `chainid`: the chain ID that fixes this chain's slot in an aux Merkle tree.
    pub chain_id: ChainId,
    /// `previousblockhash`: the block the candidate extends.
    pub previous_block_hash: BlockHash,
    /// `coinbasevalue`: what the candidate pays its reward address, in the unit the producer
    /// answers it in (10^-8 of the coin, rounded down).
    pub coinbase_value: u64,
    /// `bits`: the target in compact form, one a header of this chain may hold.
    pub bits: CompactTarget,
    /// `height`: the candidate's height.
    pub height: Height,
    /// `target`, or `_target` from a producer configured to name it so: the full target, any
    /// 256-bit number. It is not compared with `bits`.
    pub full_target: FullTarget,
}

impl AuxBlock {
    /// The answer `answer` holds. Fields other than the seven are not read.
    ///
    /// # Errors
    ///
    /// See [`AuxBlockError`].
    pub fn from_json(answer: &Value) -> Result<Self, AuxBlockError> {
        let fields = answer.as_object().ok_or(AuxBlockError::NotAnObject)?;
        let full_target_name = match (fields.get("target"), fields.get("_target")) {
            (Some(_), Some(_)) => return Err(AuxBlockError::TwoFullTargets),
            (None, Some(_)) => "_target",
            // With neither, the missing field is reported under its default name.
            (Some(_), None) | (None, None) => "target",
        };
        let mut full_target = hex_field::<32>(fields, full_target_name)?;
        full_target.reverse();
        let chain_id = number_field(fields, "chainid")?;
        Ok(Self {
            block_hash: hash_field(fields, "hash")?,
            chain_id: ChainId(
                u32::try_from(chain_id)
                    .map_err(|_| AuxBlockError::InvalidField { name: "chainid" })?,
            ),
            previous_block_hash: hash_field(fields, "previousblockhash")?,
            coinbase_value: number_field(fields, "coinbasevalue")?,
            bits: CompactTarget::from_bits(u32::from_be_bytes(hex_field::<4>(fields, "bits")?))
                .map_err(AuxBlockError::Bits)?,
            height: Height(number_field(fields, "height")?),
            full_target: FullTarget::from_be_bytes(full_target),
        })
    }
}

/// Why a JSON value is not the answer to `createauxblock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxBlockError {
    /// The answer is not a JSON object.
    NotAnObject,
    /// The field `name` is missing.
    MissingField { name: &'static str },
    /// The field `name` has another JSON type, another length, a digit that is not lowercase
    /// hex, or a number out of the field's range.
    InvalidField { name: &'static str },
    /// The answer has both `target` and `_target`.
    TwoFullTargets,
    /// `bits` is eight hex digits that are not the compact target of a header.
    Bits(CompactTargetError),
}

impl fmt::Display for AuxBlockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAnObject => write!(formatter, "the answer is not an object"),
            Self::MissingField { name } => write!(formatter, "the field {name} is missing"),
            Self::InvalidField { name } => write!(formatter, "the field {name} is invalid"),
            Self::TwoFullTargets => write!(formatter, "both target and _target are present"),
            Self::Bits(error) => write!(formatter, "the field bits is invalid: {error}"),
        }
    }
}

impl std::error::Error for AuxBlockError {}

/// `block_hash` as `uint256::GetHex` writes it: the hex of its bytes in reversed order.
pub fn block_hash_to_get_hex(block_hash: &BlockHash) -> String {
    let mut reversed_bytes = *block_hash.as_bytes();
    reversed_bytes.reverse();
    Digest(reversed_bytes).to_string()
}

fn field<'a>(
    fields: &'a Map<String, Value>,
    name: &'static str,
) -> Result<&'a Value, AuxBlockError> {
    fields.get(name).ok_or(AuxBlockError::MissingField { name })
}

/// The non-negative integer in the field `name`.
fn number_field(fields: &Map<String, Value>, name: &'static str) -> Result<u64, AuxBlockError> {
    field(fields, name)?
        .as_u64()
        .ok_or(AuxBlockError::InvalidField { name })
}

/// The `NUM_BYTES` bytes the field `name` writes as exactly `2 * NUM_BYTES` lowercase hex
/// digits. The length is checked before a digit is read.
fn hex_field<const NUM_BYTES: usize>(
    fields: &Map<String, Value>,
    name: &'static str,
) -> Result<[u8; NUM_BYTES], AuxBlockError> {
    let invalid = AuxBlockError::InvalidField { name };
    let digits = field(fields, name)?.as_str().ok_or(invalid)?.as_bytes();
    if digits.len() != 2 * NUM_BYTES {
        return Err(invalid);
    }
    let mut bytes = [0u8; NUM_BYTES];
    for (byte, [high_digit, low_digit]) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = lower_hex_digit_value(*high_digit).ok_or(invalid)?;
        let low = lower_hex_digit_value(*low_digit).ok_or(invalid)?;
        *byte = (high << 4) | low;
    }
    Ok(bytes)
}

/// The block hash the field `name` writes as `uint256::GetHex` does.
fn hash_field(fields: &Map<String, Value>, name: &'static str) -> Result<BlockHash, AuxBlockError> {
    let mut hash_bytes = hex_field::<DIGEST_BYTES>(fields, name)?;
    hash_bytes.reverse();
    Ok(BlockHash(Digest(hash_bytes)))
}

#[cfg(test)]
#[path = "aux_block_test.rs"]
mod aux_block_test;
