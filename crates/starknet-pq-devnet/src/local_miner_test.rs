use starknet_pq_proof_verifier::ProofFormat;
use std::time::{Duration, Instant};

use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::{ChainId, Height};
use tokio::net::TcpStream;

use super::*;
use crate::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, ISSUANCE_SCHEDULE, reward_address,
};
use crate::devnet_producer::{DevnetConfig, launch};
use crate::testnet_preset::NetworkChoice;

const WAIT: Duration = Duration::from_secs(60);
const TARGET_HEIGHT: Height = Height(3);

/// A node in memory of a network of its own: a producer when `produce_blocks`.
fn config(produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers: vec![],
        peer_names: vec![],
        seeds: vec![],
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_51"),
            // A block in the miner's first batch of hashes, all but surely.
            difficulty: 16,
            fee_params: DEFAULT_FEE_PARAMS,
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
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

/// Polls `check` until it returns `None`, failing after [`WAIT`] with what it last saw.
async fn wait_for<F, Fut>(step: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let started = Instant::now();
    while let Some(seen) = check().await {
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {step}; last seen: {seen}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_miner_makes_a_producer_s_blocks_and_is_paid_for_them() {
    let producer = launch(&config(true)).await.unwrap();
    let miner_address = reward_address(77);
    let miner = LocalMiner::launch(&producer, miner_address).await.unwrap();
    assert!(miner.mining_addr().ip().is_loopback());

    wait_for("the chain at the target height", || async {
        let height = producer.handle().head().await.unwrap().height;
        let status = miner.status();
        (height < TARGET_HEIGHT || status.proofs_accepted < TARGET_HEIGHT.0)
            .then(|| format!("height {}, the miner: {status}", height.0))
    })
    .await;
    let status = miner.status();
    assert_eq!(status.proofs_refused, 0, "{status}");
    assert_eq!(status.polls_failed, 0, "{status}");

    // The port closes with the miner, and the chain then stands still: every block of it
    // paid the miner, and none the producer.
    let mining_addr = miner.mining_addr();
    miner.shutdown().await;
    assert!(TcpStream::connect(mining_addr).await.is_err());
    let at_head = producer
        .handle()
        .account_at_head(miner_address, false)
        .await
        .unwrap();
    assert_eq!(
        at_head.record.balance,
        ISSUANCE_SCHEDULE.minted_by(at_head.head.height)
    );
    let producer_s_own = producer.handle().account(reward_address(1)).await.unwrap();
    assert_eq!(*producer_s_own.balance, 0);
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_miner_on_a_node_that_produces_nothing_is_given_no_work() {
    let node = launch(&config(false)).await.unwrap();
    let miner = LocalMiner::launch(&node, reward_address(77)).await.unwrap();
    wait_for("the miner's first call refused", || async {
        let status = miner.status();
        (status.polls_failed == 0).then(|| status.to_string())
    })
    .await;
    let status = miner.status();
    assert_eq!(status.hashes, 0, "{status}");
    assert_eq!(status.proofs_accepted, 0, "{status}");
    assert_eq!(node.handle().head().await.unwrap().height, Height::GENESIS);
    miner.shutdown().await;
    node.shutdown().await;
}

#[test]
fn errors_say_what_did_not_start() {
    let io_error = LocalMinerError::Io(io::Error::other("no port"));
    assert_eq!(
        io_error.to_string(),
        "the mining calls could not be served: no port"
    );
    let endpoint_error = LocalMinerError::Endpoint(EndpointError::NoHost);
    assert_eq!(
        endpoint_error.to_string(),
        format!("the mining calls' address: {}", EndpointError::NoHost)
    );
    let miner_error = LocalMinerError::Miner(RpcMinerError::ZeroStatusInterval);
    assert_eq!(
        miner_error.to_string(),
        format!(
            "the miner did not start: {}",
            RpcMinerError::ZeroStatusInterval
        )
    );
}
