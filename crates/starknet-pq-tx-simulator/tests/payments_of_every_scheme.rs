//! The transaction simulator's accounts take the signature schemes in turn, and a devnet
//! includes the payments of each scheme.

use starknet_pq_proof_verifier::ProofFormat;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, SeedSource, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::SigningKey;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};

const WAIT: Duration = Duration::from_secs(120);
const NUM_WORKERS: usize = SignatureScheme::ALL.len();
/// Transactions of each account that must be included before the check passes.
const TARGET_TXS_PER_ACCOUNT: u64 = 2;

fn params() -> ChainParams {
    ChainParams {
        chain_id: ChainId::from_static("DEV_47"),
        // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
        difficulty: 100_000,
        fee_params: DEFAULT_FEE_PARAMS,
        block_interval_secs: 10,
        difficulty_half_life_blocks: None,
        ..DEVNET_PARAMS
    }
}

/// A producer when `produce_blocks`; otherwise the node of the network's transaction
/// simulator.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params: params(),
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

/// The network's transaction simulator, which dials `peers`.
fn tx_simulator_config(peers: Vec<SocketAddr>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            num_accounts: NUM_WORKERS,
            payment_interval: Duration::from_millis(500),
            seed: 5,
            ..SimulatorConfig::default()
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn payments_of_every_scheme_are_included() {
    let workers: Vec<SigningKey> = (0..NUM_WORKERS)
        .map(|position| params().worker_key(&SeedSource::Public, 0, position))
        .collect();
    let schemes: Vec<SignatureScheme> = workers.iter().map(SigningKey::scheme).collect();
    assert_eq!(schemes, SignatureScheme::ALL);

    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(vec![producer_addr]))
        .await
        .unwrap();

    let started = Instant::now();
    loop {
        let mut nonces = Vec::new();
        for worker in &workers {
            let record = producer.handle().account(worker.address()).await.unwrap();
            nonces.push(record.nonce.0);
        }
        if nonces.iter().all(|&nonce| nonce >= TARGET_TXS_PER_ACCOUNT) {
            break;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for payments of every scheme: nonces by account {nonces:?}, \
             schemes {schemes:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let metrics = producer.handle().metrics().await.unwrap();
    assert_eq!(metrics.invalid_signatures, 0);
    assert_eq!(metrics.invalid_blocks, 0);

    tx_simulator.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}
