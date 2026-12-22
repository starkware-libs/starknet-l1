//! Check each period's target against the timestamps of the blocks actually mined. A busy
//! machine can mine more slowly than the configured interval even at low difficulty.
//! The producer restarts on the same data directory and continues adjusting the same chain.
//! A node that joins later validates the whole chain under the rule and
//! follows it, and a node that takes the difficulty for fixed refuses the chain and drops the
//! peer that offers it.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::difficulty_adjustment::DifficultyAdjustment;
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_net::service::NodeEvent;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::StoredHeader;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{Height, NetworkId};
use starknet_pq_pow::compact_target::FullTarget;

const WAIT: Duration = Duration::from_secs(120);
/// Blocks per adjustment: short, so that a test sees several.
const PERIOD_BLOCKS: u64 = 4;
/// Four periods, and the first block of the fifth.
const TARGET_HEIGHT: Height = Height(4 * PERIOD_BLOCKS + 1);

const PARAMS: ChainParams = ChainParams {
    network: NetworkId(48),
    // A few milliseconds a block where two seconds are asked for. Tests run unoptimized, where
    // a thread hashes a few hundred thousand headers per second.
    difficulty: 500,
    fee_params: DEFAULT_FEE_PARAMS,
    // One scheme: the test does not depend on it.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    // Above a second: timestamps a second apart are the fastest a chain can show, and the
    // difficulty rises only if that is faster than asked for.
    block_interval_secs: 2,
    difficulty_period_blocks: Some(PERIOD_BLOCKS),
    ..DEVNET_PARAMS
};

/// A node of `params`' network that keeps a pool, in memory; a producer when
/// `produce_blocks`.
fn config(params: ChainParams, peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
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
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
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

/// The headers of `node`'s chain from `head` down to genesis, by hash and by height.
async fn chain(
    node: &DevnetProducer,
    head: BlockHash,
) -> (HashMap<BlockHash, StoredHeader>, Vec<StoredHeader>) {
    let mut by_hash = HashMap::new();
    let mut by_height = Vec::new();
    let mut block_hash = head;
    loop {
        let stored = node
            .handle()
            .header(block_hash)
            .await
            .unwrap()
            .expect("a block of the chain is stored");
        by_hash.insert(block_hash, stored);
        by_height.push(stored);
        if stored.height == Height::GENESIS {
            break;
        }
        block_hash = stored.header.parent_hash;
    }
    by_height.reverse();
    (by_hash, by_height)
}

/// The adjustments in the chain `by_height` whose period took a time inside the limits, so
/// that the new target follows the blocks' timestamps and not a limit: at 4 blocks of two
/// seconds, more than 2 seconds and less than 32.
fn num_measured_adjustments(by_height: &[StoredHeader]) -> usize {
    let expected_secs = PERIOD_BLOCKS * PARAMS.block_interval_secs;
    let period = usize::try_from(PERIOD_BLOCKS).unwrap();
    let timestamp = |height: usize| by_height[height].header.timestamp;
    let head_height = by_height.len() - 1;
    (2 * period..=head_height)
        .step_by(period)
        .filter(|period_end| {
            let took_secs = timestamp(*period_end).saturating_sub(timestamp(period_end - period));
            took_secs > expected_secs / 4 && took_secs < expected_secs * 4
        })
        .count()
}

/// Every block of the chain carries exactly the target `adjustment` gives it from the
/// headers before it.
fn assert_every_target_follows_the_rule(
    adjustment: &DifficultyAdjustment,
    by_hash: &HashMap<BlockHash, StoredHeader>,
    by_height: &[StoredHeader],
) {
    for block in &by_height[1..] {
        let parent = by_hash[&block.header.parent_hash];
        assert_eq!(
            Some(block.header.difficulty_target),
            adjustment.next_target(&parent, &|hash| by_hash.get(&hash).copied()),
            "at height {}",
            block.height
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_difficulty_follows_the_rule_and_every_node_of_the_network_agrees() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let producer_config = DevnetConfig {
        data_dir: Some(data_dir.path().to_path_buf()),
        ..config(PARAMS, vec![], true)
    };
    let producer = launch(&producer_config).await.unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    wait_for("four periods", || async {
        height(&producer).await >= TARGET_HEIGHT
    })
    .await;

    // The chain up to the first block of the fifth period, read back from the producer.
    let head = producer.handle().head().await.unwrap();
    let (by_hash, by_height) = chain(&producer, head.hash).await;
    let adjustment = DifficultyAdjustment {
        block_interval_secs: PARAMS.block_interval_secs,
        period_blocks: PERIOD_BLOCKS,
    };
    let genesis_target = by_height[0].header.difficulty_target;
    assert_eq!(genesis_target, PARAMS.target());
    assert_every_target_follows_the_rule(&adjustment, &by_hash, &by_height);
    // The first period is mined at the genesis target, and a period has one target.
    let target_at = |height: u64| {
        by_height[usize::try_from(height).unwrap()]
            .header
            .difficulty_target
    };
    let timestamp_at = |height: u64| by_height[usize::try_from(height).unwrap()].header.timestamp;
    assert_eq!(target_at(1), genesis_target);
    for period in 1..=4 {
        let last = period * PERIOD_BLOCKS;
        let period_start = last - PERIOD_BLOCKS + 1;
        for height in period_start..=last {
            assert_eq!(
                target_at(height),
                target_at(period_start),
                "at height {height}"
            );
        }
        // Measure from the preceding period's last block. For the first period,
        // exclude the fixed genesis time. Check the boundary independently of next_target.
        let first = (period_start - 1).max(1);
        let span_secs = timestamp_at(last).saturating_sub(timestamp_at(first));
        let expected_secs = (last - first) * PARAMS.block_interval_secs;
        let counted_secs = span_secs.clamp(expected_secs.div_ceil(4), expected_secs * 4);
        // At starting difficulty 500 even four fourfold target increases fit 256 bits.
        let scaled = target_at(last)
            .full()
            .mul_div(counted_secs, NonZeroU64::new(expected_secs).unwrap())
            .unwrap();
        let expected = scaled
            .min(FullTarget::EASIEST)
            .to_compact_rounded_down()
            .unwrap();
        assert_eq!(
            target_at(last + 1),
            expected,
            "blocks {first} to {last} span {span_secs} s, counted as {counted_secs} s"
        );
    }

    // Stopped and started again, the producer continues its chain from its data directory:
    // the headers the rule reads are the stored ones. It mines on through an adjustment that
    // follows the time a period's timestamps span, and not a limit.
    miner.shutdown().await;
    producer.shutdown().await;
    let producer = launch(&producer_config).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let stored_head = producer.handle().head().await.unwrap();
    assert!(stored_head.height >= TARGET_HEIGHT);
    assert_eq!(
        producer.handle().header(head.hash).await.unwrap(),
        Some(by_hash[&head.hash])
    );
    let continued_height = Height(stored_head.height.0 + 2 * PERIOD_BLOCKS);
    let mut continued = (by_hash, by_height);
    let started = Instant::now();
    while u64::try_from(continued.1.len()).unwrap() <= continued_height.0
        || num_measured_adjustments(&continued.1) == 0
    {
        assert!(
            started.elapsed() < WAIT,
            "no adjustment followed a period's timestamps: {} blocks",
            continued.1.len()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let head = producer.handle().head().await.unwrap();
        continued = chain(&producer, head.hash).await;
    }
    let (by_hash, by_height) = continued;
    // The chain mined before the restart is the start of the one mined after it.
    assert_eq!(
        by_height[usize::try_from(head.height.0).unwrap()]
            .header
            .hash(),
        head.hash
    );
    assert_every_target_follows_the_rule(&adjustment, &by_hash, &by_height);

    // A node that joins now validates every header's target under the same rule and follows
    // the chain.
    let joiner = launch(&config(PARAMS, vec![producer_addr], false))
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
        .unwrap();
    assert_eq!(joined, Some(continued_head));

    // A node that takes the difficulty for fixed shares the genesis block and nothing else:
    // the headers it is sent hold a target its rule does not give, so it drops the peer that
    // sent them and stays at genesis.
    let fixed_params = ChainParams {
        difficulty_period_blocks: None,
        ..PARAMS
    };
    assert_eq!(
        fixed_params.genesis_header(Vec::new()),
        PARAMS.genesis_header(Vec::new())
    );
    let fixed = launch(&config(fixed_params, vec![], false)).await.unwrap();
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
        .expect("the fixed node drops the producer");
    assert_eq!(height(&fixed).await, Height::GENESIS);
    assert!(
        fixed
            .handle()
            .header(by_height[5].header.hash())
            .await
            .unwrap()
            .is_none()
    );

    fixed.shutdown().await;
    joiner.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}
