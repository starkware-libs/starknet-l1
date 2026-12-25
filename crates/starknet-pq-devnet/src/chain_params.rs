//! What every producer of a development network agrees on, derived from a few values: the
//! genesis header, the genesis accounts and their keys, the `NodeConfig` and the consensus
//! rules. Every number here is provisional.

use std::num::NonZeroU64;
use std::sync::Arc;

pub use starknet_pq_devnet_accounts::{
    FUNDED_KEY_TAG, RECOVERED_ACCOUNT_INDEX, SeedSource, has_long_delay,
};
use starknet_pq_devnet_accounts::{funded_policy, funded_seed};
use starknet_pq_ledger_core::{
    AccountPolicy, Amount, BLOCK_GAS_LIMIT, DelayParams, FeeParams, GasAmount, GasPrice,
    MAX_TXS_PER_BLOCK, SigningKey, UNIT_DECIMALS,
};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::candidate_book::CandidateCap;
use starknet_pq_p2p::config::{GenesisParams, NodeConfig, ProducerConfig};
use starknet_pq_p2p::hash::{Address, DomainTag};
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, ProtocolVersion};
use starknet_pq_p2p::upgrades::Upgrades;
use starknet_pq_pow::compact_target::{CompactTarget, FULL_TARGET_BYTES, FullTarget};

use crate::devnet_rules::DevnetRules;
use crate::difficulty_adjustment::DifficultyAdjustment;

// The rules of a devnet and the bounds of its parameters, which every node of a network holds
// the same: in the order of the fields of `NodeConfig`, then of `DevnetRules`.

/// The version of the peer protocol a devnet node speaks. A release that adds an upgrade raises
/// it, and the upgrade's `min_version` is the new one (design item 38).
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V1;
/// Default bid bounds in STRK base units per gas.
pub const DEFAULT_FEE_PARAMS: FeeParams =
    match FeeParams::new(GasPrice(100_000_000_000), GasPrice(1_300_000_000_000_000)) {
        Ok(params) => params,
        Err(_) => panic!("the default prices must be positive and ordered"),
    };
/// Releases have their own budget, equal to the inclusion budget by default.
pub(crate) const DEFAULT_DELAY_PARAMS: DelayParams = match DelayParams::new(BLOCK_GAS_LIMIT) {
    Ok(params) => params,
    Err(_) => panic!("the release budget must cover the heaviest transfer"),
};
/// The block interval of a network that names none, in seconds.
pub const DEFAULT_BLOCK_INTERVAL_SECS: u64 = 20;
/// The longest block interval a network can have, in seconds: a day.
pub const MAX_BLOCK_INTERVAL_SECS: u64 = 86_400;
/// How far ahead of a node's clock a block's timestamp may be, in seconds. It must cover the
/// clock disagreement between honest producers, which is not measured yet, and every delay
/// measured in block timestamps must be well above it.
pub const MAX_FUTURE_TIMESTAMP_SECS: u64 = 30;
/// The least difficulty of a network, in expected hashes per block: about what the easiest
/// target a header may hold takes, which just under half of all hashes meet.
pub const MIN_DIFFICULTY: u64 = 2;
/// The half-life of the difficulty, in block intervals: 20 minutes of blocks 20 seconds apart.
/// Shorter follows a change of the hash rate sooner, and longer keeps the difficulty steadier.
pub const DIFFICULTY_HALF_LIFE_BLOCKS: u64 = 60;
/// The reward minted per block, on top of the fees of its transactions.
pub const BLOCK_REWARD: Amount = Amount(1_000_000);

// The genesis block and state of a devnet.

/// The genesis timestamp of a network that names none, in seconds since the Unix epoch. It is
/// long past, so under the difficulty adjustment a network that starts on it is far behind its
/// schedule.
pub const DEFAULT_GENESIS_TIMESTAMP: u64 = 1_762_000_000;
/// Genesis funds the demo faucet at index zero and the simulator at index one.
pub const NUM_FUNDED_ACCOUNTS: usize = 2;
pub const SIMULATOR_SOURCE: usize = 1;
/// The faucet and simulator source each start with 10 billion STRK.
pub const FUNDED_BALANCE: Amount = Amount(10_000_000_000 * 10_u128.pow(UNIT_DECIMALS));
/// Each simulator worker starts with this amount.
pub const WORKER_BALANCE: Amount = Amount(1_000 * 10_u128.pow(UNIT_DECIMALS));
const WORKER_KEY_TAG: DomainTag = DomainTag::new("SNPQ/DEVNET-WORKER/v0");
/// Domain tag of the seed of the key a recovery of [`RECOVERED_ACCOUNT_INDEX`] installs, which
/// [`SeedSource::seed`] derives. Anyone can derive it too under [`SeedSource::Public`].
pub const RECOVERY_KEY_TAG: DomainTag = DomainTag::new("SNPQ/DEVNET-RECOVERY-KEY/v0");

// What a devnet node chooses for itself, which other nodes need not share: in the order of
// the fields of `NodeConfig`, then of `ProducerConfig`.

/// At seven or more gas per encoded byte, a block carries under 64.3 MB of transactions.
/// The 256 MiB held for pending blocks fits four such blocks. A larger sync can
/// lose its deepest pending blocks first (design §4.5 step 8).
const HELD_MAX_BYTES: usize = 1 << 28;
/// The most the pool holds: 10,000 transactions, and 128 MiB of them.
pub(crate) const POOL_LIMITS: PoolLimits = PoolLimits {
    max_txs: 10_000,
    max_bytes: 1 << 27,
};
/// A transaction stays in the pool for an hour at least.
const POOL_TX_TTL_SECS: u64 = 3_600;
/// And for this many block intervals at least, so that a network of long intervals does not
/// drop a transaction before a block is likely to take it.
const POOL_TX_TTL_INTERVALS: u64 = 60;
/// A transaction that ranks with the sender's pooled one (the same action, and for a
/// transfer or a policy change the same delay) replaces it only if its price is higher
/// by at least this many percent. One that outranks it needs no bump.
const REPLACE_BUMP_PERCENT: u64 = 10;
/// Records the executor's account cache holds.
const ACCOUNT_CACHE_SIZE: usize = 100_000;
/// An inbound peer is asked for a transaction this long after it announced it (design §2.2
/// step 3). A placeholder: Bitcoin waits 2 seconds.
const INBOUND_TX_REQUEST_DELAY_MS: u64 = 300;
/// A new inbound connection waits this long before a node asks it for what it announces, which
/// bounds the garbage signatures its inbound slots can buy to their number over this time.
pub const INBOUND_TX_WAIT_SECS: u64 = 20;
/// Transactions asked of one peer at once on its announcements, and transactions remembered
/// as announced by one peer and not yet given. Placeholders: go-ethereum's values.
const MAX_TX_REQUESTS_IN_FLIGHT_PER_PEER: usize = 256;
const MAX_TX_ANNOUNCES_TRACKED_PER_PEER: usize = 4_096;
/// Transactions are eligible for the first template built after admission.
const MATURITY_SECS: u64 = 0;
/// The rebuild interval of a template is the block interval divided by this, and at least a
/// second (*policy*, design §6.5).
const REBUILDS_PER_BLOCK_INTERVAL: u64 = 4;

/// A development network's chain ID, genesis timestamp, initial difficulty, gas price bounds,
/// signature schemes, block interval and difficulty adjustment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainParams {
    pub chain_id: ChainId,
    /// The network's upgrades. No command-line flag sets them: a node with another height for
    /// one leaves the network there.
    pub upgrades: Upgrades,
    /// The genesis header's timestamp, in seconds since the Unix epoch, at most
    /// [`MAX_BLOCK_TIMESTAMP`](starknet_pq_ledger_core::MAX_BLOCK_TIMESTAMP): when the network
    /// starts, which the difficulty adjustment counts its schedule from. Every block is stamped
    /// after it, so a network whose genesis is ahead of the clock makes no block until the clock
    /// comes near.
    pub genesis_timestamp: u64,
    /// Expected hashes per block at the genesis block's target, at least [`MIN_DIFFICULTY`].
    /// With a difficulty adjustment it is where the difficulty starts.
    pub difficulty: u64,
    /// Network bid bounds.
    pub fee_params: FeeParams,
    /// Gas available for transaction inclusion per block.
    pub block_gas_limit: GasAmount,
    /// Independent budget for delayed releases.
    pub delay_params: DelayParams,
    /// Transaction slots, excluding releases.
    pub max_txs_per_block: usize,
    /// The signature schemes the network accepts. The funded accounts take them in turn
    /// ([`Self::funded_account`]).
    pub schemes: SchemeSet,
    /// The block interval, in seconds, at least 1. The timeouts are multiples of it: how long a
    /// transaction waits aside, when a pending block is forgotten, when the transaction simulator
    /// announces again. With a difficulty adjustment the network holds it; without one the
    /// difficulty and the hash rate decide the real interval, and this should be set to what they
    /// give.
    pub block_interval_secs: u64,
    /// The half-life of the difficulty adjustment, in block intervals, at least 1: a chain this
    /// many blocks behind its schedule since genesis has half its starting difficulty, and one
    /// this many ahead twice it. `None` keeps the difficulty fixed at `difficulty`.
    pub difficulty_half_life_blocks: Option<u64>,
}

impl ChainParams {
    /// The genesis block's target: `(2^256 - 1) / difficulty` rounded down to the compact
    /// form, which a hash meets with a probability of `1 / difficulty` or just under.
    ///
    /// # Panics
    ///
    /// When `difficulty` is below [`MIN_DIFFICULTY`], which the command line refuses.
    pub fn target(&self) -> CompactTarget {
        assert!(
            self.difficulty >= MIN_DIFFICULTY,
            "a difficulty is at least {MIN_DIFFICULTY}"
        );
        let difficulty = NonZeroU64::new(self.difficulty).expect("a difficulty is at least 2");
        let full = FullTarget::from_be_bytes([0xff; FULL_TARGET_BYTES])
            .mul_div(1, difficulty)
            .expect("a quotient is at most its dividend");
        // At a difficulty of 2 the quotient is 2^255 - 1, whose three most significant bytes
        // are the easiest target's: taking the easiest is rounding down to the compact form.
        // No difficulty takes the quotient below 2^192, so it is above the hardest target.
        full.min(FullTarget::EASIEST)
            .to_compact_rounded_down()
            .expect("the target of a difficulty from 2 to 2^64 - 1 is in range")
    }

    /// What the network picks for its genesis header: its timestamp and starting target. The
    /// header itself also carries the digest of the network's config ([`Self::genesis_header`]).
    pub fn genesis_params(&self) -> GenesisParams {
        GenesisParams {
            timestamp: self.genesis_timestamp,
            difficulty_target: self.target(),
        }
    }

    /// The genesis header of this network when its genesis funds `genesis_accounts`: no
    /// parent, no transactions, no reward, and the digest of the network's config in place of a
    /// reward address ([`NodeConfig::genesis_header`]), so that networks that differ in their
    /// id, schemes, funded accounts, fee or delay parameters have different genesis hashes.
    /// The header also binds the timestamp and the starting target directly.
    pub fn genesis_header(&self, genesis_accounts: Vec<(Address, Amount)>) -> BlockHeader {
        self.node_config(genesis_accounts, false, None)
            .genesis_header()
    }

    /// The scheme of funded account `index`, and its index among the accounts of that scheme:
    /// the schemes take the indexes in turn, in tag order, so with `k` schemes account `index`
    /// is index `index / k` of the scheme at `index % k`. A network of one scheme has account
    /// `index` at index `index` of its scheme.
    pub fn funded_account(&self, index: u64) -> (SignatureScheme, u64) {
        let num_schemes = u64::try_from(self.schemes.num_schemes())
            .expect("the scheme set fits in a 16-bit mask");
        let scheme_position = usize::try_from(index % num_schemes)
            .expect("below the number of schemes, which fits a usize");
        let scheme = self
            .schemes
            .iter()
            .nth(scheme_position)
            .expect("below the number of schemes");
        (scheme, index / num_schemes)
    }

    /// The key seed of funded account `scheme_index` of `scheme`, of the scheme's seed length.
    fn funded_seed(&self, scheme: SignatureScheme, scheme_index: u64) -> Vec<u8> {
        funded_seed(self.chain_id, scheme_index, scheme)
    }

    /// The worker key for this network, stable instance and index, its seed from `seeds`.
    pub fn worker_key(&self, seeds: &SeedSource, id: u32, index: usize) -> SigningKey {
        let (scheme, _) = self.funded_account(account_index(index));
        let seed = seeds.seed(
            WORKER_KEY_TAG,
            self.chain_id,
            simulator_index(id, index),
            scheme,
        );
        SigningKey::from_seed(scheme, &seed).expect("the seed has the scheme's length")
    }

    /// How the target follows the blocks' timestamps; `None` for a fixed difficulty.
    ///
    /// # Panics
    ///
    /// When the block interval or the half-life is zero, or their product is past `u64::MAX`.
    /// The command line gives none of these.
    pub fn difficulty_adjustment(&self) -> Option<DifficultyAdjustment> {
        let half_life_blocks = self.difficulty_half_life_blocks?;
        let half_life_secs = half_life_blocks
            .checked_mul(self.block_interval_secs)
            .and_then(NonZeroU64::new)
            .expect("a half-life of 1 or more intervals of 1 second to a day");
        Some(DifficultyAdjustment {
            genesis_timestamp: self.genesis_timestamp,
            block_interval_secs: self.block_interval_secs,
            half_life_secs,
        })
    }

    pub fn rules(&self) -> DevnetRules {
        DevnetRules {
            start_target: self.target(),
            difficulty_adjustment: self.difficulty_adjustment(),
            reward: BLOCK_REWARD,
        }
    }

    /// The configuration of a node with `genesis_accounts` as the state after genesis. With
    /// `relay_txs` it keeps a transaction pool and peers announce transactions to it; a
    /// producer when `producer` is given.
    pub fn node_config(
        &self,
        genesis_accounts: Vec<(Address, Amount)>,
        relay_txs: bool,
        producer: Option<ProducerConfig>,
    ) -> NodeConfig {
        NodeConfig {
            chain_id: self.chain_id,
            relay_txs,
            upgrades: self.upgrades,
            protocol_version: PROTOCOL_VERSION,
            genesis: self.genesis_params(),
            genesis_accounts,
            signature_schemes: self.schemes,
            block_gas_limit: self.block_gas_limit,
            fee_params: self.fee_params,
            delay_params: self.delay_params,
            max_txs_per_block: self.max_txs_per_block,
            max_headers_per_reply: 500,
            max_pending_headers_per_peer: 1_000,
            max_blocks_in_flight_per_peer: 16,
            // 128 full requests, half of what the service queues to a peer's control
            // connection.
            max_sync_txs_per_pass: 4_096,
            max_pending_blocks_per_peer: 64,
            max_held_bytes: HELD_MAX_BYTES,
            block_interval_secs: self.block_interval_secs,
            max_future_timestamp_secs: MAX_FUTURE_TIMESTAMP_SECS,
            pending_forget_intervals: 6,
            pool_limits: POOL_LIMITS,
            pool_tx_ttl_secs: POOL_TX_TTL_INTERVALS
                .saturating_mul(self.block_interval_secs)
                .max(POOL_TX_TTL_SECS),
            replace_bump_percent: REPLACE_BUMP_PERCENT,
            account_cache_size: ACCOUNT_CACHE_SIZE,
            request_timeout_secs: 5,
            inbound_tx_request_delay_millis: INBOUND_TX_REQUEST_DELAY_MS,
            inbound_tx_wait_secs: INBOUND_TX_WAIT_SECS,
            max_tx_requests_in_flight_per_peer: MAX_TX_REQUESTS_IN_FLIGHT_PER_PEER,
            max_tx_announces_tracked_per_peer: MAX_TX_ANNOUNCES_TRACKED_PER_PEER,
            invalid_cache_size: 1_024,
            known_inventory_size: 4_096,
            producer,
            replace_proven_signatures: false,
            checkpoint_cap: None,
            retention: Retention::unpruned(),
            prune_batch_txs: PruneBatchTxs::DEFAULT,
        }
    }

    /// The producer settings of the devnet: every candidate pays the address its mining call
    /// names.
    pub(crate) fn producer_config(&self) -> ProducerConfig {
        ProducerConfig {
            maturity_secs: MATURITY_SECS,
            rebuild_interval_secs: (self.block_interval_secs / REBUILDS_PER_BLOCK_INTERVAL).max(1),
            candidate_cap: CandidateCap::DEFAULT,
        }
    }
}

/// Development network defaults before command-line overrides. Both this preset and
/// [`TESTNET_PARAMS`](crate::testnet_preset::TESTNET_PARAMS) share the bid bounds,
/// inclusion and release gas limits, and transaction slot count.
pub const DEVNET_PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::DEVNET,
    upgrades: Upgrades::LAUNCH_ALONE,
    genesis_timestamp: DEFAULT_GENESIS_TIMESTAMP,
    // Expected hashes per block at the start. About 20 seconds for three miners of 600,000
    // SHA-256d hashes per second each.
    difficulty: 36_000_000,
    fee_params: DEFAULT_FEE_PARAMS,
    block_gas_limit: BLOCK_GAS_LIMIT,
    delay_params: DEFAULT_DELAY_PARAMS,
    max_txs_per_block: MAX_TXS_PER_BLOCK,
    schemes: SchemeSet::all(),
    block_interval_secs: DEFAULT_BLOCK_INTERVAL_SECS,
    difficulty_half_life_blocks: Some(DIFFICULTY_HALF_LIFE_BLOCKS),
};

/// Deterministic development keys, including the policies workers install at nonce zero.
/// All of these keys are public test fixtures, except those of workers whose seeds come from a
/// secret ([`SeedSource::Secret`]).
#[derive(Default)]
pub struct FundedAccounts {
    keys: Vec<Arc<SigningKey>>,
    /// The intended policy of each account, in account order.
    policies: Vec<AccountPolicy>,
    /// The replacement key when this set includes [`RECOVERED_ACCOUNT_INDEX`].
    recovery_key: Option<Arc<SigningKey>>,
}

impl FundedAccounts {
    /// The demo faucet and transaction simulator funding source.
    pub fn new(params: &ChainParams) -> Self {
        Self::derive(params, NUM_FUNDED_ACCOUNTS, None)
    }

    /// The first `count` accounts: the funded ones for `workers` `None`, whose keys anyone can
    /// derive, or the workers of the transaction simulator instance it names, their seeds from
    /// the source beside it.
    pub fn derive(params: &ChainParams, count: usize, workers: Option<(&SeedSource, u32)>) -> Self {
        let mut accounts = Self::default();
        accounts.extend(params, workers, count);
        accounts
    }

    /// Grows the workers of transaction simulator `instance` to `count`, the new seeds from
    /// `seeds`, keeping the keys it holds.
    pub fn extend_workers(
        &mut self,
        params: &ChainParams,
        seeds: &SeedSource,
        instance: u32,
        count: usize,
    ) {
        self.extend(params, Some((seeds, instance)), count);
    }

    fn extend(&mut self, params: &ChainParams, workers: Option<(&SeedSource, u32)>, count: usize) {
        let start = self.len();
        let Some(num_accounts) = count.checked_sub(start).filter(|&num| num > 0) else {
            return;
        };
        let key = |offset: usize| {
            let index = start
                .checked_add(offset)
                .expect("below the requested count");
            if let Some((seeds, id)) = workers {
                return Arc::new(params.worker_key(seeds, id, index));
            }
            let (scheme, scheme_index) = params.funded_account(account_index(index));
            let seed = params.funded_seed(scheme, scheme_index);
            Arc::new(
                SigningKey::from_seed(scheme, &seed).expect("the seed has the scheme's length"),
            )
        };
        let num_threads = std::thread::available_parallelism()
            .map_or(1, |parallelism| parallelism.get())
            .min(num_accounts);
        // Thread `thread` derives the accounts `thread`, `thread + num_threads`, and so on.
        let per_thread: Vec<Vec<Arc<SigningKey>>> = std::thread::scope(|scope| {
            let derivations: Vec<_> = (0..num_threads)
                .map(|thread| {
                    let key = &key;
                    scope.spawn(move || {
                        (thread..num_accounts)
                            .step_by(num_threads)
                            .map(key)
                            .collect()
                    })
                })
                .collect();
            derivations
                .into_iter()
                .map(|derivation| derivation.join().expect("deriving a key does not panic"))
                .collect()
        });
        self.keys.extend(
            (0..num_accounts)
                .map(|offset| Arc::clone(&per_thread[offset % num_threads][offset / num_threads])),
        );
        for index in start..count {
            let policy = funded_policy(
                account_index(index),
                self.key(index).public_key().clone(),
                || self.address(0),
            );
            self.policies.push(policy);
        }
        if (account_index(start)..account_index(count)).contains(&RECOVERED_ACCOUNT_INDEX) {
            let (scheme, _) = params.funded_account(RECOVERED_ACCOUNT_INDEX);
            let (seeds, index) = workers.map_or(
                (&SeedSource::Public, RECOVERED_ACCOUNT_INDEX),
                |(seeds, id)| {
                    let position = usize::try_from(RECOVERED_ACCOUNT_INDEX)
                        .expect("the recovered account fits in memory");
                    (seeds, simulator_index(id, position))
                },
            );
            let seed = seeds.seed(RECOVERY_KEY_TAG, params.chain_id, index, scheme);
            self.recovery_key = Some(Arc::new(
                SigningKey::from_seed(scheme, &seed).expect("the seed has the scheme's length"),
            ));
        }
    }

    /// The signing key of account `index`, shared.
    pub fn shared_key(&self, index: usize) -> Arc<SigningKey> {
        Arc::clone(&self.keys[index])
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The signing key of account `index`.
    pub fn key(&self, index: usize) -> &SigningKey {
        &self.keys[index]
    }

    /// The replacement key for [`RECOVERED_ACCOUNT_INDEX`], if present.
    pub fn recovery_key(&self, index: usize) -> Option<&SigningKey> {
        self.recovery_key
            .as_deref()
            .filter(|_| account_index(index) == RECOVERED_ACCOUNT_INDEX)
    }

    /// [`Self::recovery_key`], shared.
    pub fn shared_recovery_key(&self, index: usize) -> Option<Arc<SigningKey>> {
        self.recovery_key
            .clone()
            .filter(|_| account_index(index) == RECOVERED_ACCOUNT_INDEX)
    }

    /// The original address, unchanged by setup or recovery.
    pub fn address(&self, index: usize) -> Address {
        self.keys[index].address()
    }

    /// The policy intended for this account after setup.
    pub fn policy(&self, index: usize) -> &AccountPolicy {
        &self.policies[index]
    }

    /// The state after genesis: every account holds [`FUNDED_BALANCE`].
    pub fn genesis_accounts(&self) -> Vec<(Address, Amount)> {
        self.keys
            .iter()
            .map(|key| (key.address(), FUNDED_BALANCE))
            .collect()
    }
}

/// Each instance owns a separate range of worker and distributor keys.
pub fn simulator_index(instance: u32, position: usize) -> u64 {
    let position = u32::try_from(position).expect("the simulator account limit fits in u32");
    (u64::from(instance) << 32) | u64::from(position)
}

/// A position in the funded accounts list, in the units used for key derivation.
pub fn account_index(position: usize) -> u64 {
    u64::try_from(position).expect("a funded account index fits in u64")
}

/// The reward address of the producer numbered `producer_id`: the id in the last eight bytes,
/// big-endian, so that it reads off the hex.
pub fn reward_address(producer_id: u64) -> Address {
    let mut bytes = [0; 32];
    bytes[24..].copy_from_slice(&producer_id.to_be_bytes());
    Address::from(bytes)
}

/// What a stored chain of `config`'s network depends on, as one line: the genesis hash, which
/// covers the chain ID, the signature schemes, the accounts the genesis state funds, the
/// price bounds, the delay parameters and the block limits ([`NodeConfig::genesis_header`]), and
/// `difficulty_adjustment`, the rule the targets of its blocks follow, if it has one, which the
/// genesis hash does not cover. A data directory is bound to it, so a later run with other
/// parameters is refused instead of continuing a chain it cannot extend. The upgrades after the
/// first are left out, so a release that adds one continues the chain.
pub fn network_params(
    config: &NodeConfig,
    difficulty_adjustment: Option<DifficultyAdjustment>,
) -> String {
    let mut params = format!("genesis={}", config.genesis_header().hash());
    // A chain of a fixed difficulty is bound by its genesis hash alone.
    if let Some(difficulty_adjustment) = difficulty_adjustment {
        params.push_str(&format!(
            " block-interval-secs={} difficulty-half-life-secs={}",
            difficulty_adjustment.block_interval_secs, difficulty_adjustment.half_life_secs,
        ));
    }
    params
}

#[cfg(test)]
#[path = "chain_params_test.rs"]
mod chain_params_test;
