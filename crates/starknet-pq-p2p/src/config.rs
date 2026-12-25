//! Node configuration: the network's rules, and every constant the design leaves as *policy*
//! or open. The numbers a network picks are provisional (design, "For the implementation").

use core::fmt;

use starknet_pq_ledger_core::domain_tags::GENESIS_CONFIG_TAG;
use starknet_pq_ledger_core::{
    Amount, DelayParams, Encode, FeeParams, GasAmount, Height, LedgerHash, LedgerHasher,
    MAX_BLOCK_TIMESTAMP, MAX_TX_GAS, SignatureScheme, encode_len, encode_list,
};
use starknet_pq_pow::compact_target::CompactTarget;

use crate::block::{BlockHeader, MAX_TXS_PER_BLOCK_WIRE};
use crate::candidate_book::CandidateCap;
use crate::checkpoint_cap::CheckpointCap;
use crate::hash::{Address, BlockHash, Digest};
use crate::merkle::tx_list_root;
use crate::message::MAX_HEADERS_PER_MESSAGE;
use crate::pool::PoolLimits;
use crate::pruning::{PruneBatchTxs, min_prune_batch_txs};
use crate::release_outcome::release_commitment;
use crate::retention::Retention;
use crate::scheme_set::SchemeSet;
use crate::tx_execution::ExecutionParams;
use crate::units::{ChainId, ProtocolVersion};
use crate::upgrades::{UpgradeId, Upgrades};

/// Block-production settings; `None` for a node that produces no blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProducerConfig {
    /// A transaction is mature, and so goes into a template, this many seconds after it
    /// entered the pool (design §6.2).
    pub maturity_secs: u64,
    /// A request on the same head rebuilds the template once this long has passed since its
    /// last rebuild, or sooner if one of its transactions left the pool (design §6.5).
    pub rebuild_interval_secs: u64,
    /// The most candidates remembered for reward addresses on one head (design §6.8).
    pub candidate_cap: CandidateCap,
}

/// What a network picks for its genesis header (design §6.6). The header's other fields follow
/// from the rest of the config ([`NodeConfig::genesis_header`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenesisParams {
    /// Unix time in seconds, at most [`MAX_BLOCK_TIMESTAMP`].
    pub timestamp: u64,
    /// The target the first block's is computed from.
    pub difficulty_target: CompactTarget,
}

/// Everything a node needs besides its storage and rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeConfig {
    pub chain_id: ChainId,
    /// Whether this node keeps a transaction pool and wants transaction announcements (design
    /// §2.0, `relay_txs`). A producer sets it.
    pub relay_txs: bool,
    /// The rules of each height (design item 38).
    pub upgrades: Upgrades,
    /// The protocol version this node speaks and announces, at least the `min_version` of every
    /// upgrade in `upgrades`.
    pub protocol_version: ProtocolVersion,
    /// What the network picks for its genesis header (design §6.6); the header itself is
    /// [`Self::genesis_header`].
    pub genesis: GenesisParams,
    /// The state after genesis: `(address, balance)` pairs. Empty on a real network; a
    /// development network may fund accounts here. The genesis hash covers the list in this
    /// order ([`Self::genesis_config_digest`]).
    pub genesis_accounts: Vec<(Address, Amount)>,
    /// The signature schemes the network accepts: a transaction with a signature under another
    /// scheme is never includable. An account's keys may be of any of these.
    pub signature_schemes: SchemeSet,
    /// The most gas the transactions of one block may have together; at least
    /// [`MAX_TX_GAS`], so every transaction fits a block of its own.
    pub block_gas_limit: GasAmount,
    /// Bid bounds committed at genesis.
    pub fee_params: FeeParams,
    /// Release budget per block.
    pub delay_params: DelayParams,
    /// At most this many transactions per block (design §4.5 step 3, size); at most
    /// [`MAX_TXS_PER_BLOCK_WIRE`].
    pub max_txs_per_block: usize,
    /// Headers per `Headers` reply (design §3.3); at most [`MAX_HEADERS_PER_MESSAGE`].
    pub max_headers_per_reply: usize,
    /// Headers and pending blocks held from one peer's header sync before the next page is
    /// requested (design §3.8, testnet candidate).
    pub max_pending_headers_per_peer: usize,
    /// Blocks whose transactions are requested at once from a syncing peer (design §3.5).
    pub max_blocks_in_flight_per_peer: usize,
    /// The most transactions one pass of a peer's sync asks for (design §3.5 step 4); the rest
    /// of the window follows as its blocks are stored. A block that alone lacks more is still
    /// asked for whole, in a pass of its own. It keeps the requests of one event well under
    /// what a peer's send queue holds, at 32 transactions a request.
    pub max_sync_txs_per_pass: usize,
    /// Pending blocks first announced by one peer (design §4.9).
    pub max_pending_blocks_per_peer: usize,
    /// The most bytes of transactions held for pending blocks alone (design §4.5 step 7,
    /// `held_for_pending`), as encoded. Past it pending blocks are forgotten, the deepest first,
    /// then the oldest (§4.5 step 8), a header sync's too. It should fit the transactions of
    /// what syncs fetch at once, `max_blocks_in_flight_per_peer` full blocks for each syncing
    /// peer, or their syncs lose their far ends and end early.
    pub max_held_bytes: usize,
    /// The expected block interval, for the pending-block timeout.
    pub block_interval_secs: u64,
    /// `F` of design §6.3: a block stamped more than this many seconds ahead of the local
    /// clock is not accepted yet. It bounds how far the chain's time runs ahead of real time,
    /// and so by how much a producer can shorten a delay measured in block timestamps.
    pub max_future_timestamp_secs: u64,
    /// `N` of design §4.5 step 8: a pending block is forgotten after this many intervals.
    pub pending_forget_intervals: u64,
    pub pool_limits: PoolLimits,
    /// A pool transaction is dropped this long after it entered the pool (`pool_tx_ttl`,
    /// design §5.3 E6). Housekeeping, not expiry.
    pub pool_tx_ttl_secs: u64,
    /// Minimum percentage increase in price when neither
    /// transaction takes precedence by action or delay (§4.4).
    pub replace_bump_percent: u64,
    /// Records the executor's account cache holds (design §5.2).
    pub account_cache_size: usize,
    /// After this long without a reply, a transaction request moves to the next announcer,
    /// and a peer that owes headers or transaction lists is disconnected (design §3.7). Also
    /// how long a peer has to send its `Handshake` after its connection comes up (design
    /// §2.1).
    pub request_timeout_secs: u64,
    /// How long after an inbound peer announced a transaction the node may first ask it for
    /// the transaction; an outbound peer is asked at once (design §2.2 step 3). Zero asks an
    /// inbound peer at once too.
    pub inbound_tx_request_delay_millis: u64,
    /// How long a new inbound connection waits before the node does work for it that is costly
    /// and that its sender gets for free (design §2.2): until then it is not asked for the
    /// transactions it announces, and it is asked for proven ranges only when no established
    /// peer is connected. Blocks and syncs do not wait. Zero makes no peer wait.
    pub inbound_tx_wait_secs: u64,
    /// The most transactions the node asks one peer for at once on its announcements (design
    /// §4.3): one it announces past that waits until a request with it ends. Other requests
    /// are not held to it, and count toward it: those a pending block needs, those of a
    /// stored block's copy, and those that move to the peer as a fallback.
    pub max_tx_requests_in_flight_per_peer: usize,
    /// The most transactions the node remembers one peer announced and has not been given:
    /// those asked of it, those that wait to be, and those whose request is delayed. One it
    /// announces past that is ignored, and fetched when another peer announces it. The
    /// requests not held to the limit above are not held to this one, and count toward it.
    pub max_tx_announces_tracked_per_peer: usize,
    /// Capacity of each of the valid signature, invalid signature and invalid block caches.
    pub invalid_cache_size: usize,
    /// Capacity of each peer's `known_inventory`.
    pub known_inventory_size: usize,
    pub producer: Option<ProducerConfig>,
    /// Whether the node replaces the signatures of the transactions its proven chain covers
    /// with their records (design §8.7), after which it cannot serve them, in the blocks past
    /// those `retention` keeps proven signatures for. Off on a prover's node, which proves from
    /// them.
    pub replace_proven_signatures: bool,
    /// The most checkpoints the node keeps (design §8.7): each time it makes one past this
    /// many, its oldest go. It then serves the ranges before the oldest it kept under that
    /// one's proof, with their digests (design §8.5). `None` for a node that keeps every
    /// checkpoint.
    pub checkpoint_cap: Option<CheckpointCap>,
    /// What the node keeps of the blocks behind its head. A node that deletes bodies must
    /// have no proof verifier: its proven chain would read the lists of blocks it pruned.
    pub retention: Retention,
    /// The most transactions one batch of the pruning pass takes, a batch a tick. A node that
    /// prunes by depth needs at least what its chain's full blocks add each second
    /// ([`min_prune_batch_txs`]); a node that does not never reads it.
    pub prune_batch_txs: PruneBatchTxs,
}

impl NodeConfig {
    /// What the network fixes for the execution of transactions in a block at `height`.
    pub fn execution_params(&self, height: Height) -> ExecutionParams {
        ExecutionParams {
            chain_id: self.chain_id,
            signature_schemes: self.signature_schemes,
            unsafe_schemes: self.upgrades.at(height).unsafe_schemes,
            fee_params: self.fee_params,
            delay_params: self.delay_params,
        }
    }

    /// The digest the genesis header carries in place of a reward address: `H(`
    /// [`GENESIS_CONFIG_TAG`]`, config)` over what every node of the network must agree on
    /// besides the header's own fields, the upgrades and the caller's `ConsensusRules`. The
    /// preimage is, in the canonical encoding: `chain_id`; `genesis_accounts` as a `u32` count,
    /// then each address and its balance as a `u128`, in the list's order; `signature_schemes`
    /// as a `u32` count, then each scheme's tag in tag order; `block_gas_limit`; `fee_params`;
    /// `delay_params`; and `max_txs_per_block` as a `u64`.
    pub fn genesis_config_digest(&self) -> Digest {
        let mut preimage = self.chain_id.encode();
        encode_len(self.genesis_accounts.len(), &mut preimage);
        for (address, balance) in &self.genesis_accounts {
            address.encode_to(&mut preimage);
            balance.encode_to(&mut preimage);
        }
        let schemes: Vec<SignatureScheme> = self.signature_schemes.iter().collect();
        encode_list(&schemes, &mut preimage);
        self.block_gas_limit.encode_to(&mut preimage);
        self.fee_params.encode_to(&mut preimage);
        self.delay_params.encode_to(&mut preimage);
        u64::try_from(self.max_txs_per_block)
            .expect("a usize fits a u64")
            .encode_to(&mut preimage);
        LedgerHasher::hash(GENESIS_CONFIG_TAG, &preimage)
    }

    /// The genesis header (design §6.6): valid by definition, never reverted. It has no parent,
    /// no transactions and no reward, so its `reward_address` holds
    /// [`Self::genesis_config_digest`] instead: two networks that differ in a field the digest
    /// covers differ in their genesis hash. Networks that differ only in their `ConsensusRules`
    /// or in a later upgrade can share one.
    pub fn genesis_header(&self) -> BlockHeader {
        BlockHeader {
            upgrade_id: self.upgrades.at(Height::GENESIS).id,
            parent_hash: BlockHash::default(),
            height: Height::GENESIS,
            tx_list_commitment: tx_list_root(&[]),
            release_commitment: release_commitment(&[]),
            gas_used: GasAmount(0),
            reward_address: Address(self.genesis_config_digest()),
            timestamp: self.genesis.timestamp,
            difficulty_target: self.genesis.difficulty_target,
        }
    }

    /// Checks the bounds the node relies on.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.max_txs_per_block == 0 || self.max_txs_per_block > MAX_TXS_PER_BLOCK_WIRE {
            return Err(ConfigError::TxsPerBlock {
                value: self.max_txs_per_block,
            });
        }
        if self.max_headers_per_reply == 0 || self.max_headers_per_reply > MAX_HEADERS_PER_MESSAGE {
            return Err(ConfigError::HeadersPerReply {
                value: self.max_headers_per_reply,
            });
        }
        if let Some(upgrade) = self
            .upgrades
            .as_slice()
            .iter()
            .find(|upgrade| upgrade.min_version > self.protocol_version)
        {
            return Err(ConfigError::UpgradeNeedsNewerVersion {
                upgrade_id: upgrade.id,
            });
        }
        if self.block_gas_limit < MAX_TX_GAS {
            return Err(ConfigError::BlockGasLimit {
                value: self.block_gas_limit,
            });
        }
        if self.genesis.timestamp > MAX_BLOCK_TIMESTAMP {
            return Err(ConfigError::GenesisTimestamp {
                timestamp: self.genesis.timestamp,
            });
        }
        for (is_zero, what) in [
            (self.block_interval_secs == 0, "block_interval_secs"),
            (
                self.pending_forget_intervals == 0,
                "pending_forget_intervals",
            ),
            (self.request_timeout_secs == 0, "request_timeout_secs"),
            (
                self.max_tx_requests_in_flight_per_peer == 0,
                "max_tx_requests_in_flight_per_peer",
            ),
            (
                self.max_tx_announces_tracked_per_peer == 0,
                "max_tx_announces_tracked_per_peer",
            ),
            (
                self.max_pending_headers_per_peer == 0,
                "max_pending_headers_per_peer",
            ),
            (
                self.max_blocks_in_flight_per_peer == 0,
                "max_blocks_in_flight_per_peer",
            ),
            (self.max_sync_txs_per_pass == 0, "max_sync_txs_per_pass"),
            (
                self.max_pending_blocks_per_peer == 0,
                "max_pending_blocks_per_peer",
            ),
            (self.max_held_bytes == 0, "max_held_bytes"),
            (self.pool_limits.max_txs == 0, "pool_limits.max_txs"),
            (self.pool_limits.max_bytes == 0, "pool_limits.max_bytes"),
            (self.pool_tx_ttl_secs == 0, "pool_tx_ttl_secs"),
        ] {
            if is_zero {
                return Err(ConfigError::Zero { what });
            }
        }
        // After the check that the block interval is positive.
        let min = min_prune_batch_txs(self.max_txs_per_block, self.block_interval_secs);
        if self.retention.prunes_by_depth() && self.prune_batch_txs.get() < min {
            return Err(ConfigError::PruneBatchTxs {
                value: self.prune_batch_txs.get(),
                min,
            });
        }
        if let Some(producer) = &self.producer
            && producer.rebuild_interval_secs == 0
        {
            return Err(ConfigError::Zero {
                what: "producer.rebuild_interval_secs",
            });
        }
        Ok(())
    }

    /// When a peer whose connection came up at `now` is given up on if its `Handshake` has
    /// not arrived. A local timer, so a time past the last second is the last second.
    pub(crate) const fn handshake_deadline(&self, now: u64) -> u64 {
        now.saturating_add(self.request_timeout_secs)
    }

    /// When a `GetHeaders` or `GetBlockTxHashes` sent at `now` is given up on.
    pub(crate) const fn sync_reply_deadline(&self, now: u64) -> u64 {
        now.saturating_add(self.request_timeout_secs)
    }

    /// Whether a timestamp exceeds the local clock tolerance. A later clock
    /// can accept the same timestamp, so this check never invalidates a block.
    pub(crate) const fn is_too_new(&self, timestamp: u64, now: u64) -> bool {
        timestamp > now.saturating_add(self.max_future_timestamp_secs)
    }
}

/// A configuration the node cannot run with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// `max_txs_per_block` is above [`MAX_TXS_PER_BLOCK_WIRE`] or zero.
    TxsPerBlock { value: usize },
    /// `max_headers_per_reply` is above [`MAX_HEADERS_PER_MESSAGE`] or zero.
    HeadersPerReply { value: usize },
    /// The `min_version` of this upgrade is above `protocol_version`: the node would refuse
    /// peers of its own version.
    UpgradeNeedsNewerVersion { upgrade_id: UpgradeId },
    /// `block_gas_limit` is below [`MAX_TX_GAS`], the most gas one transaction can have:
    /// a transaction could fit no block.
    BlockGasLimit { value: GasAmount },
    /// The genesis timestamp exceeds [`MAX_BLOCK_TIMESTAMP`].
    GenesisTimestamp { timestamp: u64 },
    /// A value that must be positive is zero (`what` names it).
    Zero { what: &'static str },
    /// `prune_batch_txs` of a node that prunes by depth is below `min`, what the chain's full
    /// blocks add each second ([`min_prune_batch_txs`]): a node that deletes bodies would
    /// fall behind without end. One that deletes undo records alone would keep up with less,
    /// and is held to the same bound.
    PruneBatchTxs { value: usize, min: usize },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TxsPerBlock { value } => write!(
                formatter,
                "max_txs_per_block {value} must be 1..={MAX_TXS_PER_BLOCK_WIRE}"
            ),
            Self::HeadersPerReply { value } => {
                write!(
                    formatter,
                    "max_headers_per_reply {value} must be 1..={MAX_HEADERS_PER_MESSAGE}"
                )
            }
            Self::UpgradeNeedsNewerVersion { upgrade_id } => write!(
                formatter,
                "upgrade {upgrade_id} needs a higher protocol version than this node's"
            ),
            Self::BlockGasLimit { value } => write!(
                formatter,
                "block_gas_limit {value} must be at least {MAX_TX_GAS}, the most gas of one \
                 transaction"
            ),
            Self::GenesisTimestamp { timestamp } => write!(
                formatter,
                "genesis timestamp {timestamp} is above {MAX_BLOCK_TIMESTAMP}, the last a block \
                 may carry"
            ),
            Self::Zero { what } => write!(formatter, "{what} must be positive"),
            Self::PruneBatchTxs { value, min } => write!(
                formatter,
                "prune_batch_txs {value} must be at least {min}, the transactions the chain's \
                 full blocks add each second"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
#[path = "config_test_support.rs"]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "config_test.rs"]
mod config_test;
