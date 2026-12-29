//! Producers and miners make a chain between them: producers alone make no block; once each
//! has a miner on its mining calls, blocks of more than one of them join one chain on every
//! node; every block carries an AuxPoW that holds the work of the block's target; and the reward
//! goes to the address its miner named, not to the producer.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_ledger_core::Amount;
use starknet_pq_pow::aux_pow::AUX_POW_CHAIN_ID;
use starknet_pq_proof_verifier::ProofFormat;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, ISSUANCE_SCHEDULE, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::storage::ChainHead;
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};

/// Expected hashes per block; see `three_producers.rs`.
const TEST_DIFFICULTY: u64 = 100_000;
/// Blocks on the chain, at the least, before the checks.
const TARGET_HEIGHT: Height = Height(12);
/// Miners with a block on the chain, at the least, before the checks. A height alone does not
/// give it: blocks come faster than a miner polls for work, and the miner of a block asks for
/// work at once, so it makes the next block too in about 2 cases of 3, and all of
/// [`TARGET_HEIGHT`] blocks in about 1 run of 100. The test waits for the second miner instead,
/// which fails only if one miner makes every block of [`WAIT`], hundreds of them.
const MIN_MINERS_WITH_BLOCKS: usize = 2;
const WAIT: Duration = Duration::from_secs(120);
/// The reward addresses the miners name, one per producer: none is a producer's own.
const MINER_IDS: [u64; 3] = [71, 72, 73];

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_48"),
    difficulty: TEST_DIFFICULTY,
    fee_params: DEFAULT_FEE_PARAMS,
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A producer when `produce_blocks`; otherwise the node of the network's transaction
/// simulator.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: produce_blocks,
        produce_blocks,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: None,
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: ProofFormat::Standard,
        replace_proven_signatures: false,
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        finality: FINALITY,
        retention: Retention::full_archive(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// The network's transaction simulator, which dials `peers` and sends two payments a second.
fn tx_simulator_config(peers: Vec<SocketAddr>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            num_accounts: 8,
            payment_interval: Duration::from_millis(500),
            seed: 3,
            ..SimulatorConfig::default()
        },
    }
}

/// Polls `check` until it returns `true`, failing after [`WAIT`].
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The head all of `nodes` are on, at [`TARGET_HEIGHT`] or above; `None` while they differ or are
/// below it.
///
/// With every producer among `nodes`, no later block takes the returned one off the chain: a head
/// gives way only to more work and a producer takes proofs only for blocks on its head, so
/// nothing is mined on a competitor of the returned block.
async fn common_head_at_target(nodes: &[&DevnetProducer]) -> Option<ChainHead> {
    let mut heads = Vec::with_capacity(nodes.len());
    for node in nodes {
        heads.push(node.handle().head().await.unwrap());
    }
    let head = heads[0];
    (head.height >= TARGET_HEIGHT && heads.iter().all(|other| other.hash == head.hash))
        .then_some(head)
}

/// The blocks of a chain that pay one miner: how many, and the rewards the schedule gives
/// them at their heights.
#[derive(Clone, Copy, Debug)]
struct MinedBlocks {
    num_blocks: u64,
    rewards: Amount,
}

/// The blocks each miner has on the chain from `head_hash` down to genesis, in the order of
/// [`MINER_IDS`]. Checks that every one of these blocks pays a miner and carries an AuxPoW that
/// holds the work of its target.
async fn blocks_by_miner(producer: &DevnetProducer, head_hash: BlockHash) -> [MinedBlocks; 3] {
    let miner_addresses = MINER_IDS.map(reward_address);
    let mut blocks_of = [MinedBlocks {
        num_blocks: 0,
        rewards: Amount(0),
    }; 3];
    let mut block_hash = head_hash;
    loop {
        let stored = producer
            .handle()
            .header(block_hash)
            .await
            .unwrap()
            .expect("a block of the chain is stored");
        let aux_pow = producer.handle().aux_pow(block_hash).await.unwrap();
        if stored.height == Height::GENESIS {
            assert_eq!(aux_pow, None, "genesis has no AuxPoW");
            return blocks_of;
        }
        let aux_pow = aux_pow.expect("every block but genesis has an AuxPoW");
        assert_eq!(
            aux_pow.check(
                &block_hash,
                AUX_POW_CHAIN_ID,
                stored.header.difficulty_target
            ),
            Ok(())
        );
        let miner_index = miner_addresses
            .iter()
            .position(|address| *address == stored.header.reward_address)
            .expect("every block pays the address a miner named");
        let mined = &mut blocks_of[miner_index];
        mined.num_blocks += 1;
        mined.rewards = mined
            .rewards
            .checked_add(ISSUANCE_SCHEDULE.block_reward(stored.height))
            .expect("the rewards of a chain are at most the schedule's total");
        block_hash = stored.header.parent_hash;
    }
}

fn num_miners_with_blocks(blocks_of: &[MinedBlocks; 3]) -> usize {
    blocks_of
        .iter()
        .filter(|mined| mined.num_blocks > 0)
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn producers_make_blocks_only_with_miners_which_are_paid_for_them() {
    let producer_0 = launch(&config(vec![], true)).await.unwrap();
    let addr_0 = producer_0.handle().local_addr().unwrap();
    let producer_1 = launch(&config(vec![addr_0], true)).await.unwrap();
    let addr_1 = producer_1.handle().local_addr().unwrap();
    let producer_2 = launch(&config(vec![addr_0, addr_1], true)).await.unwrap();
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(vec![addr_0, addr_1]))
        .await
        .unwrap();
    wait_for(
        "the producers and the transaction simulator connected",
        || async {
            producer_0.handle().num_peers().await.unwrap() == 3
                && producer_1.handle().num_peers().await.unwrap() == 3
                && producer_2.handle().num_peers().await.unwrap() == 2
        },
    )
    .await;

    // Without a miner the producers have candidates and nobody to mine them: the chain stays
    // at genesis, over a time in which a miner would have made several blocks.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for producer in [&producer_0, &producer_1, &producer_2] {
        assert!(
            producer
                .handle()
                .request_template()
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            producer.handle().head().await.unwrap().height,
            Height::GENESIS
        );
    }

    // A miner on each producer's mining calls, each paid at an address of its own.
    let mut miners = Vec::new();
    for (producer, miner_id) in [&producer_0, &producer_1, &producer_2]
        .into_iter()
        .zip(MINER_IDS)
    {
        let miner = LocalMiner::launch(producer, reward_address(miner_id))
            .await
            .unwrap();
        miners.push(miner);
    }
    let nodes = [&producer_0, &producer_1, &producer_2, &tx_simulator.node];
    wait_for(
        "every node on one head at the target height, on blocks of two miners",
        || async {
            let Some(head) = common_head_at_target(&nodes).await else {
                return false;
            };
            let blocks_of = blocks_by_miner(&producer_0, head.hash).await;
            num_miners_with_blocks(&blocks_of) >= MIN_MINERS_WITH_BLOCKS
        },
    )
    .await;

    // A miner counts a proof once the producer's answer reaches it, after the block is stored.
    wait_for(
        "the miners to count the proofs of the chain's blocks",
        || async {
            let proofs_accepted: u64 = miners
                .iter()
                .map(|miner| miner.status().proofs_accepted)
                .sum();
            proofs_accepted >= TARGET_HEIGHT.0
        },
    )
    .await;
    // The miners stop, so the chain stands still.
    let mut proofs_accepted = 0;
    for miner in miners {
        let status = miner.status();
        assert_eq!(status.proofs_refused, 0, "{status}");
        proofs_accepted += status.proofs_accepted;
        miner.shutdown().await;
    }
    assert!(proofs_accepted >= TARGET_HEIGHT.0, "{proofs_accepted}");
    wait_for("every node on one head once the miners stopped", || async {
        common_head_at_target(&nodes).await.is_some()
    })
    .await;

    // The chain, from the first producer's head down to genesis.
    let head = producer_0.handle().head().await.unwrap();
    let blocks_of = blocks_by_miner(&producer_0, head.hash).await;
    let num_blocks: u64 = blocks_of.iter().map(|mined| mined.num_blocks).sum();
    assert!(num_blocks >= TARGET_HEIGHT.0);
    assert!(
        num_miners_with_blocks(&blocks_of) >= MIN_MINERS_WITH_BLOCKS,
        "the blocks are one miner's: {blocks_of:?}"
    );

    // Each miner was paid the reward of each of its blocks, by the block's height, and the
    // fees of the transaction simulator's payments in them on top; the producers, whose
    // candidates these were, nothing.
    for (address, mined) in MINER_IDS.map(reward_address).into_iter().zip(blocks_of) {
        let record = producer_0.handle().account(address).await.unwrap();
        assert!(
            record.balance >= mined.rewards,
            "miner {address:?} holds {}, less than the rewards of its blocks: {mined:?}",
            record.balance
        );
        assert_eq!(*record.balance == 0, mined.num_blocks == 0);
    }
    for producer_id in 1..=3 {
        let record = producer_0
            .handle()
            .account(reward_address(producer_id))
            .await
            .unwrap();
        assert_eq!(*record.balance, 0);
    }

    tx_simulator.shutdown().await;
    producer_2.shutdown().await;
    producer_1.shutdown().await;
    producer_0.shutdown().await;
}
