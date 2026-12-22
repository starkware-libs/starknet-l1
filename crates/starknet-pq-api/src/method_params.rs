//! What the methods take, by name. A parameter the method does not know is refused, so a
//! misspelled `at` cannot silently read the head.

use serde::Deserialize;
use serde::de::{Deserializer, Error as _};
use starknet_pq_ledger_core::HEX_PREFIX;
use starknet_pq_net::service::BlockSelector;
use starknet_pq_p2p::chain::ForkRange;
use starknet_pq_p2p::units::Height;

use crate::decimal_u64::u64_from_decimal;
use crate::hex_param::{DigestParam, digest_from_hex};

/// Empty named or positional parameters for methods without arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoParams {}

/// The parameters of `spq_getAccount`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountParams {
    pub address: DigestParam,
    /// The block the read must be at: the read fails unless it is the head.
    #[serde(default)]
    pub at: Option<DigestParam>,
}

/// The parameters of `spq_submitTransaction`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitParams {
    /// The transaction's canonical encoding, as hex.
    pub transaction: String,
}

/// The parameters of `spq_getTransactionStatus`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusParams {
    pub hash: DigestParam,
    /// The block the read must be at: the read fails unless it is the head.
    #[serde(default)]
    pub at: Option<DigestParam>,
}

/// The word that names the head as a `block_id`.
const LATEST: &str = "latest";

/// A `block_id`, always a string: a block's hash as `0x` and 64 lowercase hex digits; a height
/// on the current chain as the API writes one, in decimal digits alone, with no sign and no
/// leading zero, at most `u64::MAX`; or `"latest"` for the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockId(pub BlockSelector);

impl<'de> Deserialize<'de> for BlockId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const NOT_A_BLOCK_ID: &str = "block_id must be a string: a block hash as 0x and 64 \
                                      lowercase hex digits; a height in decimal digits alone, \
                                      with no sign and no leading zero, at most \
                                      18446744073709551615; or \"latest\"";
        let Ok(text) = String::deserialize(deserializer) else {
            return Err(D::Error::custom(NOT_A_BLOCK_ID));
        };
        if text == LATEST {
            return Ok(Self(BlockSelector::Head));
        }
        if text.starts_with(HEX_PREFIX) {
            return digest_from_hex(&text)
                .map(|digest| Self(BlockSelector::Hash(DigestParam(digest).block_hash())))
                .map_err(|error| D::Error::custom(format!("block_id: {error}")));
        }
        u64_from_decimal(&text)
            .map(|height| Self(BlockSelector::Height(Height(height))))
            .ok_or_else(|| D::Error::custom(NOT_A_BLOCK_ID))
    }
}

/// Both bounds are required together. Empty parameters request the live window.
pub struct ForkParams {
    pub range: Option<ForkRange>,
}

impl<'de> Deserialize<'de> for ForkParams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(
            untagged,
            deny_unknown_fields,
            expecting = "expected no parameters or only from_height and to_height as decimal strings"
        )]
        enum Bounds {
            Latest {},
            Range {
                from_height: String,
                to_height: String,
            },
        }

        let Some(Bounds::Range {
            from_height,
            to_height,
        }) = Option::<Bounds>::deserialize(deserializer)?
        else {
            return Ok(Self { range: None });
        };
        let height = |text: &str| {
            u64_from_decimal(text)
                .map(Height)
                .ok_or_else(|| D::Error::custom("expected a canonical decimal height"))
        };
        let range = ForkRange::new(height(&from_height)?, height(&to_height)?)
            .ok_or_else(|| D::Error::custom("expected 1 to 256 heights in ascending order"))?;
        Ok(Self { range: Some(range) })
    }
}

/// The parameters of `spq_getBlock`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockParams {
    pub block_id: BlockId,
    /// Whether to return the transactions' bodies beside their hashes.
    #[serde(default)]
    pub bodies: bool,
    /// Whether to return the list of the block's releases.
    #[serde(default)]
    pub releases: bool,
    /// Whether to return the canonical encodings of the header and of the transactions'
    /// bodies, as hex, beside the decoded fields.
    #[serde(default)]
    pub raw: bool,
}

#[cfg(test)]
#[path = "method_params_test.rs"]
mod method_params_test;
