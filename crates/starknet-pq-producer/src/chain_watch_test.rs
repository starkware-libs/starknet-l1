use starknet_pq_pow::compact_target::CompactTarget;
use std::collections::{HashMap, HashSet};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use starknet_pq_p2p::hash::Digest;
use starknet_pq_p2p::storage::{Arrival, BlockStatus};
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::work::Work;

use super::*;

/// Headers by hash, as the producer would serve them.
struct Headers(HashMap<BlockHash, StoredHeader>);

impl Headers {
    fn genesis() -> (Self, BlockHeader) {
        let genesis = BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash::default(),
            height: Height::GENESIS,
            tx_list_commitment: Digest::default(),
            release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
            gas_used: GasAmount(0),
            reward_address: Address::default(),
            timestamp: 1,
            difficulty_target: CompactTarget::EASIEST,
        };
        let mut headers = HashMap::new();
        headers.insert(
            genesis.hash(),
            StoredHeader {
                header: genesis,
                height: Height::GENESIS,
                total_work: Work::ZERO,
                status: BlockStatus::Stored,
                arrival: Arrival::GENESIS,
                validated_secs: Some(0),
            },
        );
        (Self(headers), genesis)
    }

    /// Adds a child of `parent` rewarded to producer `producer` with `gas`, returning its hash.
    fn add(&mut self, parent: BlockHash, producer: u8, gas: u64) -> BlockHash {
        let parent_timestamp = self.0[&parent].header.timestamp;
        self.add_at(parent, producer, gas, parent_timestamp)
    }

    /// [`Self::add`] with the child's timestamp.
    fn add_at(&mut self, parent: BlockHash, producer: u8, gas: u64, timestamp: u64) -> BlockHash {
        let parent_stored = self.0[&parent];
        let header = BlockHeader {
            parent_hash: parent,
            height: parent_stored.height.plus(1),
            reward_address: Address::from([producer; 32]),
            gas_used: GasAmount(gas),
            timestamp,
            // Every added block gets a transaction-list commitment of its own, so that two
            // children of one parent with the same producer and gas are two blocks.
            tx_list_commitment: Digest([u8::try_from(self.0.len()).unwrap(); 32]),
            release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
            ..parent_stored.header
        };
        let hash = header.hash();
        self.0.insert(
            hash,
            StoredHeader {
                header,
                height: parent_stored.height.plus(1),
                total_work: parent_stored.total_work.plus(Work::from(1)),
                status: BlockStatus::Stored,
                arrival: Arrival::GENESIS,
                validated_secs: Some(0),
            },
        );
        hash
    }

    fn head(&self, hash: BlockHash) -> ChainHead {
        let stored = self.0[&hash];
        ChainHead {
            hash,
            height: stored.height,
            total_work: stored.total_work,
        }
    }

    /// The header of `hash`, which no block in these tests is the node's own.
    async fn lookup(&self, hash: BlockHash) -> Option<(StoredHeader, bool)> {
        self.0.get(&hash).map(|stored| (*stored, false))
    }

    /// The blocks from genesis to `hash`, as the watch keeps them.
    fn chain_to(&self, hash: BlockHash) -> Vec<ChainBlock> {
        let mut chain = Vec::new();
        let mut current = hash;
        loop {
            let stored = self.0[&current];
            chain.push(ChainBlock {
                hash: current,
                reward_address: stored.header.reward_address,
                gas_used: stored.header.gas_used,
                timestamp: stored.header.timestamp,
                own: false,
            });
            if stored.height == Height::GENESIS {
                break;
            }
            current = stored.header.parent_hash;
        }
        chain.reverse();
        chain
    }
}

#[tokio::test]
async fn extensions_add_without_dropping_and_a_reorg_counts_its_depth() {
    let (mut headers, genesis) = Headers::genesis();
    let mut watch = ChainWatch::new(&genesis);
    assert_eq!(watch.height(), Height::GENESIS);
    assert_eq!(watch.head().hash, genesis.hash());

    let a1 = headers.add(genesis.hash(), 1, 0);
    let a2 = headers.add(a1, 1, 10);
    let switch = watch
        .switch_to_head(headers.head(a2), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(
        switch,
        HeadSwitch {
            height: Height(2),
            dropped: 0,
            added: 2,
        }
    );
    assert_eq!(watch.head().hash, a2);
    assert_eq!(watch.blocks_by(Address::from([1; 32])), 2);
    assert_eq!(watch.blocks_with_txs(), 1);
    assert_eq!(watch.gas_used(), 10);
    assert_eq!(watch.num_reorgs(), 0);

    // A heavier side chain from a1 replaces a2.
    let b2 = headers.add(a1, 2, 0);
    let b3 = headers.add(b2, 2, 7);
    let switch = watch
        .switch_to_head(headers.head(b3), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(
        switch,
        HeadSwitch {
            height: Height(3),
            dropped: 1,
            added: 2,
        }
    );
    assert_eq!(watch.head().hash, b3);
    assert_eq!(watch.blocks_by(Address::from([1; 32])), 1);
    assert_eq!(watch.blocks_by(Address::from([2; 32])), 2);
    assert_eq!(watch.blocks_with_txs(), 1);
    assert_eq!(watch.gas_used(), 7);
    assert_eq!(watch.num_reorgs(), 1);
    assert_eq!(watch.max_reorg_depth(), 1);
    assert_eq!(watch.blocks_dropped(), 1);

    // Back to genesis's other child, two deep.
    let c1 = headers.add(genesis.hash(), 3, 0);
    let switch = watch
        .switch_to_head(headers.head(c1), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(
        switch,
        HeadSwitch {
            height: Height(1),
            dropped: 3,
            added: 1,
        }
    );
    assert_eq!(watch.num_reorgs(), 2);
    assert_eq!(watch.max_reorg_depth(), 3);
    assert_eq!(watch.blocks_dropped(), 4);
    assert_eq!(watch.blocks_by(Address::from([2; 32])), 0);

    // The same head again changes nothing.
    let switch = watch
        .switch_to_head(headers.head(c1), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(
        switch,
        HeadSwitch {
            height: Height(1),
            dropped: 0,
            added: 0,
        }
    );
}

#[tokio::test]
async fn a_missing_header_and_a_foreign_genesis_are_errors() {
    let (headers, genesis) = Headers::genesis();
    let mut watch = ChainWatch::new(&genesis);
    let unknown = BlockHash(Digest([8; 32]));
    let unknown_head = ChainHead {
        hash: unknown,
        height: Height(1),
        total_work: Work::from(1),
    };
    assert_eq!(
        watch
            .switch_to_head(unknown_head, |hash| headers.lookup(hash))
            .await,
        Err(ChainWatchError::MissingHeader(unknown))
    );

    let (mut other_headers, other_genesis) = {
        let (mut other_headers, mut other_genesis) = Headers::genesis();
        other_genesis.timestamp = 2;
        other_headers.0.clear();
        other_headers.0.insert(
            other_genesis.hash(),
            StoredHeader {
                header: other_genesis,
                height: Height::GENESIS,
                total_work: Work::ZERO,
                status: BlockStatus::Stored,
                arrival: Arrival::GENESIS,
                validated_secs: Some(0),
            },
        );
        (other_headers, other_genesis)
    };
    let foreign = other_headers.add(other_genesis.hash(), 1, 0);
    assert_eq!(
        watch
            .switch_to_head(other_headers.head(foreign), |hash| other_headers
                .lookup(hash))
            .await,
        Err(ChainWatchError::ForeignGenesis(other_genesis.hash()))
    );
    // Nothing was applied.
    assert_eq!(watch.height(), Height::GENESIS);
}

#[tokio::test]
async fn a_watch_started_on_a_stored_chain_reports_it_and_continues_from_its_head() {
    let (mut headers, genesis) = Headers::genesis();
    let a1 = headers.add(genesis.hash(), 1, 0);
    let a2 = headers.add(a1, 2, 10);
    let block = |hash: BlockHash| {
        let header = headers.0[&hash].header;
        ChainBlock {
            hash,
            reward_address: header.reward_address,
            gas_used: header.gas_used,
            timestamp: header.timestamp,
            own: false,
        }
    };
    let mut watch = ChainWatch::from_main_chain([genesis.hash(), a1, a2].into_iter().map(block));
    assert_eq!(watch.height(), Height(2));
    assert_eq!(watch.head().hash, a2);
    assert_eq!(watch.blocks_by(Address::from([2; 32])), 1);
    assert_eq!(watch.blocks_with_txs(), 1);

    // The head it started on changes nothing; the next block adds one.
    let same = watch
        .switch_to_head(headers.head(a2), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!((same.dropped, same.added), (0, 0));
    let a3 = headers.add(a2, 1, 0);
    let next = watch
        .switch_to_head(headers.head(a3), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!((next.height, next.dropped, next.added), (Height(3), 0, 1));
}

#[tokio::test]
async fn block_intervals_are_the_gaps_between_the_timestamps_of_joining_blocks() {
    // Genesis is at second 1.
    let (mut headers, genesis) = Headers::genesis();
    let mut watch = ChainWatch::new(&genesis);
    assert_eq!(watch.block_intervals().count(), 0);

    // Two blocks at once, as after a sync. The first is a child of genesis, whose timestamp
    // is no mining time, so only the second is measured: 12 seconds after its parent.
    let a1 = headers.add_at(genesis.hash(), 1, 0, 1_000_010);
    let a2 = headers.add_at(a1, 1, 0, 1_000_022);
    watch
        .switch_to_head(headers.head(a2), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.block_intervals().count(), 1);
    assert_eq!(watch.block_intervals().sum_ms(), 12_000);
    let at_or_below = |watch: &ChainWatch, bound_ms: u64| {
        watch
            .block_intervals()
            .cumulative_counts()
            .find_map(|(upper_bound_ms, count)| (upper_bound_ms == bound_ms).then_some(count))
            .unwrap()
    };
    assert_eq!(at_or_below(&watch, 10_000), 0);
    assert_eq!(at_or_below(&watch, 15_000), 1);

    // A reorg from a1: the two blocks that join are measured from a1 and from each other.
    // The second is stamped before its parent, which counts as no time at all.
    let b2 = headers.add_at(a1, 2, 0, 1_000_310);
    let b3 = headers.add_at(b2, 2, 0, 1_000_300);
    watch
        .switch_to_head(headers.head(b3), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.block_intervals().count(), 3);
    assert_eq!(watch.block_intervals().sum_ms(), 12_000 + 300_000);
    assert_eq!(at_or_below(&watch, 1_000), 1);
    assert_eq!(at_or_below(&watch, 180_000), 2);
    assert_eq!(at_or_below(&watch, 300_000), 3);

    // The same head again measures nothing.
    watch
        .switch_to_head(headers.head(b3), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.block_intervals().count(), 3);

    // A reorg all the way back to genesis measures the blocks above its first one.
    let c1 = headers.add_at(genesis.hash(), 3, 0, 1_000_400);
    let c2 = headers.add_at(c1, 3, 0, 1_000_404);
    let c3 = headers.add_at(c2, 3, 0, 1_000_405);
    let c4 = headers.add_at(c3, 3, 0, 1_000_405);
    watch
        .switch_to_head(headers.head(c4), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.block_intervals().count(), 6);
    assert_eq!(watch.block_intervals().sum_ms(), 312_000 + 5_000);
}

#[test]
fn a_watch_started_on_a_stored_chain_has_measured_no_interval() {
    let block = |timestamp: u64| ChainBlock {
        hash: BlockHash::from([u8::try_from(timestamp).unwrap(); 32]),
        reward_address: Address::default(),
        gas_used: GasAmount(0),
        timestamp,
        own: false,
    };
    let watch = ChainWatch::from_main_chain([block(1), block(11), block(21)]);
    assert_eq!(watch.block_intervals().count(), 0);
    assert_eq!(
        watch.block_intervals().cumulative_counts().last(),
        Some((600_000, 0))
    );
}

#[tokio::test]
async fn the_gas_total_is_exact_for_blocks_of_the_largest_gas() {
    let (mut headers, genesis) = Headers::genesis();
    let mut watch = ChainWatch::new(&genesis);
    let a1 = headers.add(genesis.hash(), 1, u64::MAX);
    let a2 = headers.add(a1, 1, u64::MAX);
    watch
        .switch_to_head(headers.head(a1), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.gas_used(), u128::from(u64::MAX));
    // Two such blocks: more than a `u64` holds.
    watch
        .switch_to_head(headers.head(a2), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!(watch.gas_used(), 2 * u128::from(u64::MAX));
    assert_eq!(watch.blocks_with_txs(), 2);

    // A reorg to a block without gas takes both off the chain, and all of their gas.
    let b1 = headers.add(genesis.hash(), 2, 0);
    let switch = watch
        .switch_to_head(headers.head(b1), |hash| headers.lookup(hash))
        .await
        .unwrap();
    assert_eq!((switch.dropped, switch.added), (2, 1));
    assert_eq!(watch.gas_used(), 0);
    assert_eq!(watch.blocks_with_txs(), 0);
}

proptest! {
    /// On any tree of blocks and any order of heads in it, the watch holds the chain to the
    /// head it was last given, and every figure it reports is the one a walk of that chain
    /// gives.
    #[test]
    fn the_watch_reports_the_chain_to_the_last_head_of_any_sequence_of_heads(
        // Each block is a child of one of the blocks before it: the first, of genesis.
        blocks in vec(
            (
                any::<Index>(),
                1..=3_u8,
                prop_oneof![Just(0_u64), 1..50_u64, Just(u64::MAX)],
            ),
            1..24,
        ),
        heads in vec(any::<Index>(), 1..12),
    ) {
        let (mut headers, genesis) = Headers::genesis();
        let mut block_hashes = vec![genesis.hash()];
        for (parent, producer, gas) in blocks {
            let parent_hash = block_hashes[parent.index(block_hashes.len())];
            block_hashes.push(headers.add(parent_hash, producer, gas));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime without I/O or timers can be built");

        let mut watch = ChainWatch::new(&genesis);
        let mut chain = headers.chain_to(genesis.hash());
        let (mut num_reorgs, mut max_reorg_depth, mut blocks_dropped) = (0, 0, 0);
        for head in heads {
            let head_hash = block_hashes[head.index(block_hashes.len())];
            let new_chain = headers.chain_to(head_hash);
            let num_shared = chain
                .iter()
                .zip(&new_chain)
                .take_while(|(old, new)| old == new)
                .count();
            let dropped = u64::try_from(chain.len() - num_shared).unwrap();
            let added = u64::try_from(new_chain.len() - num_shared).unwrap();
            if dropped > 0 {
                num_reorgs += 1;
                max_reorg_depth = max_reorg_depth.max(dropped);
                blocks_dropped += dropped;
            }
            chain = new_chain;

            let switch = runtime.block_on(
                watch.switch_to_head(headers.head(head_hash), |hash| headers.lookup(hash)),
            );
            let height = Height(u64::try_from(chain.len() - 1).unwrap());
            prop_assert_eq!(switch, Ok(HeadSwitch { height, dropped, added }));
            prop_assert_eq!(&watch.main_chain, &chain);
            prop_assert_eq!(watch.height(), height);
            prop_assert_eq!(watch.head().hash, head_hash);

            let above_genesis = &chain[1..];
            let gas_used: u128 = above_genesis.iter().map(|block| u128::from(block.gas_used.0)).sum();
            prop_assert_eq!(watch.gas_used(), gas_used);
            let num_blocks_with_txs = above_genesis.iter().filter(|block| block.gas_used > GasAmount(0)).count();
            prop_assert_eq!(
                watch.blocks_with_txs(),
                u64::try_from(num_blocks_with_txs).unwrap()
            );
            for producer in 0..=4_u8 {
                let reward_address = Address::from([producer; 32]);
                let num_blocks = above_genesis
                    .iter()
                    .filter(|block| block.reward_address == reward_address)
                    .count();
                prop_assert_eq!(
                    watch.blocks_by(reward_address),
                    u64::try_from(num_blocks).unwrap()
                );
            }
            prop_assert_eq!(watch.num_reorgs(), num_reorgs);
            prop_assert_eq!(watch.max_reorg_depth(), max_reorg_depth);
            prop_assert_eq!(watch.blocks_dropped(), blocks_dropped);

            // A watch started on this chain reports the same totals.
            let started = ChainWatch::from_main_chain(chain.iter().copied());
            prop_assert_eq!(started.gas_used, watch.gas_used);
            prop_assert_eq!(started.num_blocks_with_txs, watch.num_blocks_with_txs);
        }
    }
}

#[tokio::test]
async fn own_blocks_are_counted_while_on_the_main_chain() {
    let (mut headers, genesis) = Headers::genesis();
    // Blocks a1 and a2 came through this node's own `submitauxblock`; b2 and b3 from a peer.
    let a1 = headers.add(genesis.hash(), 1, 0);
    let a2 = headers.add(a1, 1, 0);
    let b2 = headers.add(a1, 2, 0);
    let b3 = headers.add(b2, 2, 0);
    let own: HashSet<BlockHash> = [a1, a2].into_iter().collect();
    let lookup = |hash: BlockHash| {
        let stored = headers.0.get(&hash).copied();
        let is_own = own.contains(&hash);
        async move { stored.map(|stored| (stored, is_own)) }
    };
    let mut watch = ChainWatch::new(&genesis);
    assert_eq!(watch.own_blocks(), 0);
    watch
        .switch_to_head(headers.head(a2), lookup)
        .await
        .unwrap();
    assert_eq!(watch.own_blocks(), 2);
    assert!(watch.head().own);
    // The reorg drops a2 and keeps a1: one own block is left.
    watch
        .switch_to_head(headers.head(b3), lookup)
        .await
        .unwrap();
    assert_eq!(watch.own_blocks(), 1);
    assert!(!watch.head().own);
    // And back.
    let a3 = headers.add(a2, 1, 0);
    let a4 = headers.add(a3, 1, 0);
    let lookup = |hash: BlockHash| {
        let stored = headers.0.get(&hash).copied();
        let is_own = own.contains(&hash);
        async move { stored.map(|stored| (stored, is_own)) }
    };
    watch
        .switch_to_head(headers.head(a4), lookup)
        .await
        .unwrap();
    assert_eq!(watch.own_blocks(), 2);
}
