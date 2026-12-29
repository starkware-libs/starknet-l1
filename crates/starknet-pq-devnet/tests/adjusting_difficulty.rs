//! Checks each block's target against the timestamp its parent was mined with. The producer
//! restarts on the same data directory and continues adjusting the same chain. A node that joins
//! later validates the whole chain under the rule and follows it, and a node that takes the
//! difficulty for fixed refuses the chain and drops the peer that offers it.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_proof_verifier::ProofFormat;
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_net::service::NodeEvent;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::storage::{ArrivalSource, StoredHeader};
use starknet_pq_p2p::units::{ChainId, Height};

const WAIT: Duration = Duration::from_secs(120);
/// Blocks the producer mines before it restarts, and as many after.
const NUM_BLOCKS: u64 = 16;
/// How long before the test its network starts: a half-life of the difficulty, so that block 1
/// is at least that far behind the schedule, less its own interval.
const STARTED_SECS_AGO: u64 = HALF_LIFE_BLOCKS * BLOCK_INTERVAL_SECS;
const HALF_LIFE_BLOCKS: u64 = 4;
/// Above a second: timestamps a second apart are the fastest a chain can show, and the
/// difficulty rises only if that is faster than asked for.
const BLOCK_INTERVAL_SECS: u64 = 2;

/// The network of the test, which started [`STARTED_SECS_AGO`]. Taken once per test: every node
/// of a network has one genesis timestamp.
fn params_of_a_network_started_before_now() -> ChainParams {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    ChainParams {
        chain_id: ChainId::from_static("DEV_48"),
        genesis_timestamp: now - STARTED_SECS_AGO,
        // A few milliseconds a block where two seconds are asked for. Tests run unoptimized, where
        // a thread hashes a few hundred thousand headers per second.
        difficulty: 500,
        fee_params: DEFAULT_FEE_PARAMS,
        block_interval_secs: BLOCK_INTERVAL_SECS,
        difficulty_half_life_blocks: Some(HALF_LIFE_BLOCKS),
        ..DEVNET_PARAMS
    }
}

/// A node of `params`' network that keeps a pool, in memory; a producer when
/// `produce_blocks`.
fn config(params: ChainParams, peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks,
        data_dir: None,
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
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

/// Polls `check` until it returns `true`, failing after [`WAIT`].
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn height(node: &DevnetProducer) -> Height {
    node.handle().head().await.unwrap().height
}

/// The headers of `node`'s chain up to `head`, by height from genesis.
async fn chain(node: &DevnetProducer, head: BlockHash) -> Vec<StoredHeader> {
    let mut by_height = Vec::new();
    let mut block_hash = head;
    loop {
        let stored = node
            .handle()
            .header(block_hash)
            .await
            .unwrap()
            .expect("a block of the chain is stored");
        by_height.push(stored);
        if stored.height == Height::GENESIS {
            break;
        }
        block_hash = stored.header.parent_hash;
    }
    by_height.reverse();
    by_height
}

/// Every block of the chain carries exactly the target the adjustment of `params` gives it from
/// its parent.
fn assert_every_target_follows_the_rule(params: &ChainParams, by_height: &[StoredHeader]) {
    let adjustment = params.difficulty_adjustment().unwrap();
    for pair in by_height.windows(2) {
        let [parent, block] = pair else {
            panic!("a window of two blocks");
        };
        assert_eq!(
            block.header.difficulty_target,
            adjustment.next_target(params.genesis_params(), &parent.header),
            "at height {}",
            block.height
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_difficulty_follows_the_rule_and_every_node_of_the_network_agrees() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let params = params_of_a_network_started_before_now();
    let producer_config = DevnetConfig {
        data_dir: Some(data_dir.path().to_path_buf()),
        ..config(params, vec![], true)
    };
    let producer = launch(&producer_config).await.unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    wait_for("the first blocks", || async {
        height(&producer).await >= Height(NUM_BLOCKS)
    })
    .await;

    // The chain so far, read back from the producer.
    let head = producer.handle().head().await.unwrap();
    let by_height = chain(&producer, head.hash).await;
    let [genesis, first, second, ..] = by_height[..] else {
        panic!("a chain of {NUM_BLOCKS} blocks");
    };
    assert_eq!(genesis.header.difficulty_target, params.target());
    assert_every_target_follows_the_rule(&params, &by_height);
    // The genesis block is on schedule. Block 1 is late, by a half-life less its own interval at
    // least, so block 2 is easier by 2^(3/4) at least: checked independently of `next_target`.
    assert_eq!(first.header.difficulty_target, params.target());
    assert!(first.header.timestamp >= params.genesis_timestamp + STARTED_SECS_AGO);
    let eased = params
        .target()
        .full()
        .mul_div(168, NonZeroU64::new(100).unwrap())
        .unwrap();
    assert!(second.header.difficulty_target.full() > eased);

    // Stopped and started again, the producer continues its chain from its data directory:
    // the parent the rule reads and the genesis block it counts from are the stored ones.
    miner.shutdown().await;
    producer.shutdown().await;
    let producer = launch(&producer_config).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let stored_head = producer.handle().head().await.unwrap();
    assert!(stored_head.height >= head.height);
    // The header is as it was, but that the start made it a synced one: no finality window had
    // decided it.
    let mut restarted_from = *by_height.last().expect("the chain has a head");
    restarted_from.arrival.source = ArrivalSource::Synced;
    assert_eq!(
        producer.handle().header(head.hash).await.unwrap(),
        Some(restarted_from)
    );
    let continued_height = Height(stored_head.height.0 + NUM_BLOCKS);
    wait_for("the blocks after the restart", || async {
        height(&producer).await >= continued_height
    })
    .await;
    let continued_head = producer.handle().head().await.unwrap();
    let by_height = chain(&producer, continued_head.hash).await;
    // The chain mined before the restart is the start of the one mined after it.
    assert_eq!(
        by_height[usize::try_from(head.height.0).unwrap()]
            .header
            .hash(),
        head.hash
    );
    assert_every_target_follows_the_rule(&params, &by_height);

    // A node that joins now validates every header's target under the same rule and follows
    // the chain.
    let joiner = launch(&config(params, vec![producer_addr], false))
        .await
        .unwrap();
    let continued_head = *by_height.last().expect("the chain has a head");
    wait_for("the joiner to sync", || async {
        height(&joiner).await >= continued_head.height
    })
    .await;
    let joined = joiner
        .handle()
        .header(continued_head.header.hash())
        .await
        .unwrap()
        .expect("the joiner holds the head it reached");
    // The same block, which each node holds with the times of its own clock: the joiner
    // asked for it.
    assert_eq!(
        joined,
        StoredHeader {
            arrival: joined.arrival,
            validated_secs: joined.validated_secs,
            ..continued_head
        }
    );
    assert!(joined.validated_secs.is_some());
    assert_eq!(joined.arrival.source, ArrivalSource::Synced);

    // Fixed and adjusting nodes have no common block. Header sync disconnects them
    // when it cannot find a fork point in the locator.
    let fixed_params = ChainParams {
        difficulty_half_life_blocks: None,
        ..params
    };
    let fixed = launch(&config(fixed_params, vec![], false)).await.unwrap();
    let fixed_genesis =
        fixed_params.genesis_header(NetworkChoice::Devnet.genesis_accounts(&fixed_params));
    assert_eq!(
        fixed.handle().head().await.unwrap().hash,
        fixed_genesis.hash()
    );
    let mut events = fixed.handle().subscribe();
    fixed.handle().add_static_peer(producer_addr).await.unwrap();
    let dropped = async {
        let mut connected = false;
        loop {
            match events.recv().await.unwrap() {
                NodeEvent::PeerConnected { .. } => connected = true,
                NodeEvent::PeerDisconnected { .. } if connected => break,
                _ => {}
            }
        }
    };
    tokio::time::timeout(WAIT, dropped)
        .await
        .expect("the nodes with different genesis hashes disconnect");
    assert_eq!(height(&fixed).await, Height::GENESIS);
    assert_eq!(
        fixed.handle().head().await.unwrap().hash,
        fixed_genesis.hash()
    );
    assert_eq!(
        fixed.handle().header(first.header.hash()).await.unwrap(),
        None
    );

    fixed.shutdown().await;
    joiner.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}
