//! The producer's main chain as seen from its head changes: which blocks each switch dropped and
//! added, how deep the reorgs went, and whose blocks survived. These are the propagation
//! figures the design wants from a test network (design §7.1).

use core::fmt;

use starknet_pq_metrics::histogram::Histogram;
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::hash::{Address, BlockHash};
use starknet_pq_p2p::storage::{ChainHead, StoredHeader};
use starknet_pq_p2p::units::{GasAmount, Height};

/// What the watch keeps per main-chain block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainBlock {
    pub hash: BlockHash,
    pub reward_address: Address,
    /// The header's `gas_used`: zero for a block without transactions.
    pub gas_used: GasAmount,
    /// The header's timestamp, in seconds since the Unix epoch.
    pub timestamp: u64,
    /// Whether this node stored the block from a proof handed in to it (`submitauxblock`):
    /// one of its own blocks.
    pub own: bool,
}

/// The buckets of [`ChainWatch::block_intervals`], in milliseconds: 1 second to 10 minutes.
pub const BLOCK_INTERVAL_BOUNDS_MS: &[u64] = &[
    1_000, 2_000, 5_000, 10_000, 15_000, 20_000, 30_000, 45_000, 60_000, 90_000, 120_000, 180_000,
    300_000, 600_000,
];

/// What one head change did to the main chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadSwitch {
    pub height: Height,
    /// Blocks of the old main chain no longer on it; zero for a plain extension.
    pub dropped: u64,
    pub added: u64,
}

/// The head's ancestry could not be walked back to the known chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainWatchError {
    /// The producer has no stored header for this block.
    MissingHeader(BlockHash),
    /// The walk reached a genesis other than the watched chain's.
    ForeignGenesis(BlockHash),
}

impl fmt::Display for ChainWatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHeader(block_hash) => {
                write!(formatter, "no validated header for block {block_hash}")
            }
            Self::ForeignGenesis(block_hash) => {
                write!(
                    formatter,
                    "block {block_hash} descends from another genesis"
                )
            }
        }
    }
}

impl std::error::Error for ChainWatchError {}

/// The main chain from genesis, by height, with reorg counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainWatch {
    /// The block at height `h` is at index `h`.
    main_chain: Vec<ChainBlock>,
    /// The totals below are over the blocks of `main_chain` above genesis. They follow every
    /// block that joins or leaves, so that reading one does not walk the chain.
    gas_used: u128,
    num_blocks_with_txs: u64,
    num_own_blocks: u64,
    num_reorgs: u64,
    max_reorg_depth: u64,
    blocks_dropped: u64,
    block_intervals: Histogram,
}

impl ChainWatch {
    pub fn new(genesis: &BlockHeader) -> Self {
        Self::on_genesis(ChainBlock {
            hash: genesis.hash(),
            reward_address: genesis.reward_address,
            gas_used: genesis.gas_used,
            timestamp: genesis.timestamp,
            own: false,
        })
    }

    /// A watch that starts on `main_chain`, genesis first: the chain a producer continues
    /// from its storage. The reorg counters start at zero, and the block intervals empty.
    ///
    /// # Panics
    ///
    /// If `main_chain` is empty: a chain has at least its genesis block.
    pub fn from_main_chain(main_chain: impl IntoIterator<Item = ChainBlock>) -> Self {
        let mut blocks = main_chain.into_iter();
        let genesis = blocks.next().expect("a chain has a genesis block");
        let mut chain_watch = Self::on_genesis(genesis);
        for block in blocks {
            chain_watch.push(block);
        }
        chain_watch
    }

    fn on_genesis(genesis: ChainBlock) -> Self {
        Self {
            main_chain: vec![genesis],
            gas_used: 0,
            num_blocks_with_txs: 0,
            num_own_blocks: 0,
            num_reorgs: 0,
            max_reorg_depth: 0,
            blocks_dropped: 0,
            block_intervals: Histogram::new(BLOCK_INTERVAL_BOUNDS_MS),
        }
    }

    /// Walks from `head` back to the first block already on the watched chain, through
    /// `header` (the producer's validated headers, each with whether it is one of the node's
    /// own blocks), and replaces everything above it.
    /// `head.height` is the height of `head.hash`, as in the producer's own head record. The work
    /// is in proportion to the blocks that leave and join, not to the length of the chain.
    ///
    /// # Errors
    ///
    /// A block on the way has no validated header, or the walk ended at another genesis.
    pub async fn switch_to_head<Fut>(
        &mut self,
        head: ChainHead,
        header: impl Fn(BlockHash) -> Fut,
    ) -> Result<HeadSwitch, ChainWatchError>
    where
        Fut: Future<Output = Option<(StoredHeader, bool)>>,
    {
        let mut new_blocks = Vec::new();
        let mut current = head.hash;
        let mut current_height = head.height;
        let fork_height = loop {
            if let Some(height) = self.index_at(current, current_height) {
                break height;
            }
            let Some((stored, own)) = header(current).await else {
                return Err(ChainWatchError::MissingHeader(current));
            };
            if stored.height == Height::GENESIS {
                return Err(ChainWatchError::ForeignGenesis(current));
            }
            new_blocks.push(ChainBlock {
                hash: current,
                reward_address: stored.header.reward_address,
                gas_used: stored.header.gas_used,
                timestamp: stored.header.timestamp,
                own,
            });
            current = stored.header.parent_hash;
            current_height = stored
                .height
                .minus(1)
                .expect("a block above genesis has a parent height");
        };
        // Genesis is at index zero, so it never leaves.
        let dropped_blocks = self.main_chain.split_off(fork_height + 1);
        for block in &dropped_blocks {
            self.remove_from_totals(block);
        }
        let dropped = dropped_blocks.len();
        new_blocks.reverse();
        let added = new_blocks.len();
        for block in new_blocks {
            // The genesis timestamp is a constant of the network, not when mining began: the
            // gap to the first block says nothing about the block interval.
            if self.height() > Height::GENESIS {
                let parent_timestamp = self.head().timestamp;
                let interval_secs = block.timestamp.saturating_sub(parent_timestamp);
                self.block_intervals
                    .observe_ms(interval_secs.saturating_mul(1_000));
            }
            self.push(block);
        }
        let dropped = u64::try_from(dropped).expect("a chain length fits in a u64");
        if dropped > 0 {
            self.num_reorgs += 1;
            self.max_reorg_depth = self.max_reorg_depth.max(dropped);
            self.blocks_dropped += dropped;
        }
        Ok(HeadSwitch {
            height: self.height(),
            dropped,
            added: u64::try_from(added).expect("a chain length fits in a u64"),
        })
    }

    /// The index of `block_hash` on the watched chain, given that its height is `height`. A
    /// block's height is its index on every chain from this genesis, so only that index is
    /// looked at.
    fn index_at(&self, block_hash: BlockHash, height: Height) -> Option<usize> {
        let found = usize::try_from(height.0).ok().filter(|index| {
            self.main_chain
                .get(*index)
                .is_some_and(|block| block.hash == block_hash)
        });
        debug_assert_eq!(
            found,
            self.main_chain
                .iter()
                .rposition(|block| block.hash == block_hash),
            "a block is on the chain exactly when it is the block at its height",
        );
        found
    }

    /// Puts `block` on top of the chain and counts it in the totals.
    fn push(&mut self, block: ChainBlock) {
        self.gas_used += u128::from(block.gas_used.0);
        if block.gas_used > GasAmount(0) {
            self.num_blocks_with_txs += 1;
        }
        if block.own {
            self.num_own_blocks += 1;
        }
        self.main_chain.push(block);
    }

    /// Takes `block`, which has just left the chain, out of the totals.
    fn remove_from_totals(&mut self, block: &ChainBlock) {
        self.gas_used -= u128::from(block.gas_used.0);
        if block.gas_used > GasAmount(0) {
            self.num_blocks_with_txs -= 1;
        }
        if block.own {
            self.num_own_blocks -= 1;
        }
    }

    pub fn height(&self) -> Height {
        Height(u64::try_from(self.main_chain.len() - 1).expect("a chain length fits in a u64"))
    }

    pub fn head(&self) -> ChainBlock {
        *self
            .main_chain
            .last()
            .expect("the chain always holds genesis")
    }

    /// Counts blocks above genesis paying `reward_address` by scanning the main chain.
    pub fn blocks_by(&self, reward_address: Address) -> u64 {
        self.count(|block| block.reward_address == reward_address)
    }

    /// Main-chain blocks this node stored from proofs handed in to it, as far as it remembers
    /// (`Node::is_own_block`): none of those from before it started.
    pub fn own_blocks(&self) -> u64 {
        debug_assert_eq!(
            self.num_own_blocks,
            self.count(|block| block.own),
            "the count kept of own blocks is the count on the chain",
        );
        self.num_own_blocks
    }

    /// Main-chain blocks with at least one transaction.
    pub fn blocks_with_txs(&self) -> u64 {
        debug_assert_eq!(
            self.num_blocks_with_txs,
            self.count(|block| block.gas_used > GasAmount(0)),
            "the count kept of blocks with transactions is the count on the chain",
        );
        self.num_blocks_with_txs
    }

    /// Gas of the main chain's blocks above genesis. A reorg can lower it.
    pub fn gas_used(&self) -> u128 {
        debug_assert_eq!(
            self.gas_used,
            self.main_chain[1..]
                .iter()
                .map(|block| u128::from(block.gas_used.0))
                .sum::<u128>(),
            "the gas kept is the gas of the chain's blocks",
        );
        self.gas_used
    }

    /// Counts matching blocks above genesis.
    fn count(&self, predicate: impl Fn(&ChainBlock) -> bool) -> u64 {
        u64::try_from(
            self.main_chain[1..]
                .iter()
                .filter(|block| predicate(block))
                .count(),
        )
        .expect("a chain length fits in a u64")
    }

    pub const fn num_reorgs(&self) -> u64 {
        self.num_reorgs
    }

    pub const fn max_reorg_depth(&self) -> u64 {
        self.max_reorg_depth
    }

    pub const fn blocks_dropped(&self) -> u64 {
        self.blocks_dropped
    }

    /// The time between the timestamps of each block that joined the main chain since the
    /// watch started and its parent's, to the second. Blocks learned in a sync count like
    /// blocks relayed, and a block that joins again after a reorg counts again. A child of
    /// genesis is not measured: the genesis timestamp is not a time anything was mined at.
    pub const fn block_intervals(&self) -> &Histogram {
        &self.block_intervals
    }
}

#[cfg(test)]
#[path = "chain_watch_test.rs"]
mod chain_watch_test;
