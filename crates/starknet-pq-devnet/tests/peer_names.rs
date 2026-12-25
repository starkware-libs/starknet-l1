//! A peer given by name: the name is resolved, the peer is dialed, and the two nodes sync.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, Height};

const WAIT: Duration = Duration::from_secs(120);

fn config(produce_blocks: bool, peer_names: Vec<String>) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers: vec![],
        peer_names,
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_47"),
            difficulty: 100_000,
            fee_params: DEFAULT_FEE_PARAMS,
            schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks,
        data_dir: None,
        storage_engine: Default::default(),
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        inbound_tx_wait_secs: 1,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_given_by_name_is_resolved_and_dialed() {
    let producer = launch(&config(true, vec![])).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let port = producer_addr.port();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    // `localhost` may resolve to an IPv6 address too, where nothing listens: the IPv4 one
    // connects all the same. The second name does not resolve at all and is only retried.
    let names = vec![
        format!("localhost:{port}"),
        "no-such-host.invalid:9000".to_string(),
    ];
    let follower = launch(&config(false, names)).await.unwrap();
    let started = Instant::now();
    loop {
        let synced = follower.handle().num_peers().await.unwrap() == 1
            && follower.handle().head().await.unwrap().height >= Height(3);
        if synced {
            break;
        }
        assert!(
            started.elapsed() < WAIT,
            "the follower never synced by name"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    follower.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}
