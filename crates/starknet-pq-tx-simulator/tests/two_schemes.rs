//! A devnet that accepts two signature schemes funds accounts of both, in turn, and its
//! transaction simulator's payments from accounts of each scheme are included in its chain.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FundedAccounts, SeedSource, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, api_network_info, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::Height;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};

const WAIT: Duration = Duration::from_secs(120);
const NUM_WORKERS: usize = 4;
/// Transactions of each account that must be included before the check passes.
const TARGET_TXS_PER_ACCOUNT: u64 = 2;

/// The schemes the network accepts, in tag order: the two the authorization proofs verify.
const SCHEMES: [SignatureScheme; 2] = [
    SignatureScheme::SlhDsaSha2_128s,
    SignatureScheme::SlhBlake2s128s,
];

fn params() -> ChainParams {
    ChainParams {
        chain_id: ChainId::from_static("DEV_47"),
        // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
        difficulty: 100_000,
        fee_params: DEFAULT_FEE_PARAMS,
        schemes: SchemeSet::new(&SCHEMES).expect("two distinct schemes"),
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
        params: params(),
        network: NetworkChoice::Devnet,
        relay_txs: produce_blocks,
        produce_blocks,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: None,
        storage_engine: Default::default(),
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        inbound_tx_wait_secs: 1,
        retention: Retention::unpruned(),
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
async fn accounts_of_both_schemes_are_funded_in_turn_and_their_payments_included() {
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();

    let network = api_network_info(
        &params(),
        &FundedAccounts::new(&params()).genesis_accounts(),
    );
    assert_eq!(
        network.schemes,
        [
            SignatureScheme::SlhDsaSha2_128s,
            SignatureScheme::SlhBlake2s128s
        ]
    );
    // The genesis hash is the one the producer stored, which covers both schemes.
    assert_eq!(
        network.genesis_hash,
        producer
            .handle()
            .main_chain_at(Height::GENESIS)
            .await
            .unwrap()
            .unwrap()
    );
    // The schemes take the workers in turn, in tag order.
    let schemes: Vec<SignatureScheme> = (0..NUM_WORKERS)
        .map(|position| {
            params()
                .worker_key(&SeedSource::Public, 0, position)
                .scheme()
        })
        .collect();
    assert_eq!(
        schemes,
        vec![SCHEMES[0], SCHEMES[1], SCHEMES[0], SCHEMES[1]]
    );

    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(vec![producer_addr]))
        .await
        .unwrap();

    // Every account, of either scheme, has had payments included.
    let workers: Vec<_> = (0..NUM_WORKERS)
        .map(|position| {
            params()
                .worker_key(&SeedSource::Public, 0, position)
                .address()
        })
        .collect();
    let started = Instant::now();
    loop {
        let mut nonces = Vec::new();
        for &address in &workers {
            nonces.push(producer.handle().account(address).await.unwrap().nonce.0);
        }
        if nonces.iter().all(|&nonce| nonce >= TARGET_TXS_PER_ACCOUNT) {
            break;
        }
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for payments of both schemes: nonces by account {nonces:?}, \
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
