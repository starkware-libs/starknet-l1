//! What `spq_getNetwork` answers: what the process supplies when it starts the API, and the
//! rules of the next block, which an upgrade can change (design item 38).

use serde::Serialize;
use starknet_pq_ledger_core::{ChainId, DelayParams, FeeParams, SignatureScheme};

use starknet_pq_p2p::hash::BlockHash;

use crate::decimal_u64::DecimalU64;

/// The API's version: its first number changes with the path (`/v0`), the others with what
/// the methods take and return, from the first release on. Until that release the API may
/// change and the version stays 0.1.0.
pub const API_VERSION: &str = "0.1.0";

/// The answer of `spq_getNetwork`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct NetworkResult {
    #[serde(flatten)]
    pub(crate) info: NetworkInfo,
    /// `Upgrade::unsafe_schemes` of the upgrade in force in the block after the head.
    pub(crate) unsafe_schemes: &'static [SignatureScheme],
}

/// The part of the answer that does not change while the process runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetworkInfo {
    /// [`API_VERSION`].
    pub api_version: &'static str,
    /// The chain ID used to sign transactions.
    pub chain_id: ChainId,
    /// The hash of the genesis block: with `chain_id`, what tells one devnet from another.
    pub genesis_hash: BlockHash,
    /// Enabled signature schemes in strictly increasing wire order, at least one.
    pub schemes: Vec<SignatureScheme>,
    /// The transaction versions accepted by `spq_submitTransaction`, in strictly increasing order.
    pub tx_versions: &'static [u8],
    /// Target interval between blocks in seconds.
    pub block_interval_seconds: DecimalU64,
    /// How far ahead of a node's clock a block's timestamp may be, in seconds.
    pub max_future_timestamp_seconds: DecimalU64,
    /// The accounts a devnet's genesis funds, of all its schemes together, whose keys anyone
    /// can derive; `None` (JSON `null`) on a network that is not a devnet. The schemes take
    /// them in turn: with `k` schemes, index `i` of the scheme at position `j` of `schemes` is
    /// funded when `i * k + j < funded_accounts`. With one scheme, the indices below
    /// `funded_accounts`.
    pub funded_accounts: Option<DecimalU64>,
    /// The commit the node was built from; `None` (JSON `null`) when the build recorded none.
    pub node_commit: Option<&'static str>,
    /// Inclusive gas price bounds. Alerts have no upper bound.
    pub fee_params: FeeParams,
    /// Release budget per block.
    pub delay_params: DelayParams,
}

#[cfg(test)]
#[path = "network_info_test.rs"]
mod network_info_test;
