//! Independent instances bootstrap through one source and resize without changing genesis.

use std::fs;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, FUNDED_BALANCE, FundedAccounts, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::{FeeParams, GasPrice};
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::AccountRecord;
use starknet_pq_p2p::transaction::{Nonce, SignatureScheme};
use starknet_pq_p2p::units::NetworkId;
use starknet_pq_producer::runner::RunError;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulator, TxSimulatorConfig};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(120);
const PARAMS: ChainParams = ChainParams {
    network: NetworkId(46),
    // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
    difficulty: 100_000,
    fee_params: DEFAULT_FEE_PARAMS,
    // One scheme: the test does not depend on it.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_period_blocks: None,
};

/// A producer when `produce_blocks`; otherwise the node of a transaction simulator.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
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
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
    }
}

/// The transaction simulator of instance `id`, which dials `peers`.
fn tx_simulator_config(peers: Vec<SocketAddr>, id: u32) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            id,
            num_accounts: 3,
            settings: None,
            payment_interval: Duration::from_millis(50),
            split_accounts: false,
            seed: 3,
        },
    }
}

async fn wait_for(simulator: &TxSimulator, num_active_accounts: usize, confirmed: u64) {
    let started = Instant::now();
    loop {
        let stats = simulator.stats();
        if stats.num_accounts == num_active_accounts && stats.confirmed >= confirmed {
            return;
        }
        assert!(
            started.elapsed() < WAIT,
            "waiting for {num_active_accounts} accounts and {confirmed} confirmations, got {stats}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_two_simulators_fund_independent_accounts_and_reload_without_a_reset() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer = launch(&config(vec![], true)).await.unwrap();
    let address = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let directory = tempdir().unwrap();
    let path = directory.path().join("load.json");
    let set_load = |count: usize, tps: u32, workers: usize| {
        fs::write(
            &path,
            format!(
                r#"{{"active_accounts":{count},"target_tps":{tps},"signing_workers":{workers}}}"#
            ),
        )
        .unwrap()
    };
    set_load(3, 20, 8);
    let mut first_config = tx_simulator_config(vec![address], 1);
    first_config.simulator.settings = Some(path.clone());
    let first = tx_simulator::launch(&first_config).await.unwrap();
    let second = tx_simulator::launch(&tx_simulator_config(vec![address], 2))
        .await
        .unwrap();
    wait_for(&first, 3, 4).await;
    wait_for(&second, 3, 4).await;
    let source = devnet_accounts.address(1);
    assert_eq!(
        producer.handle().account(source).await.unwrap().nonce,
        Nonce(2)
    );
    assert_eq!(
        producer
            .handle()
            .account(devnet_accounts.address(0))
            .await
            .unwrap(),
        AccountRecord {
            balance: FUNDED_BALANCE,
            nonce: Nonce(0)
        }
    );

    set_load(0, 0, 1);
    wait_for(&first, 0, 4).await;
    let before = first.stats();
    fs::write(&path, "{").unwrap();
    // A bad reload must not resume a paused simulator.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(first.stats().sent, before.sent);
    let new_worker = PARAMS.worker_key(1, 4).address();
    assert_eq!(
        producer.handle().account(new_worker).await.unwrap(),
        AccountRecord::default()
    );
    set_load(5, 25, 2);
    wait_for(&first, 5, before.sent + 5).await;
    let start = Instant::now();
    while producer.handle().account(new_worker).await.unwrap().nonce == Nonce(0) {
        assert!(start.elapsed() < WAIT, "new worker never sent a payment");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.shutdown().await;
    let restarted = tx_simulator::launch(&first_config).await.unwrap();
    wait_for(&restarted, 5, 2).await;
    assert_eq!(
        producer.handle().account(source).await.unwrap().nonce,
        Nonce(2)
    );
    let metrics = producer.handle().metrics().await.unwrap();
    assert_eq!(metrics.invalid_signatures, 0);
    assert_eq!(metrics.invalid_blocks, 0);
    restarted.shutdown().await;
    second.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}

#[tokio::test]
async fn the_simulator_refuses_a_price_its_funded_accounts_cannot_afford() {
    let mut simulator = tx_simulator_config(vec![], 0);
    // At 0.002 STRK per gas, five owner-only orders fit the worker's 1,000 STRK balance.
    // With the guardian, budgeting 142,744 gas per order takes 1,427.44 STRK in fees alone.
    simulator.node.params.fee_params =
        FeeParams::new(GasPrice(2_000_000_000_000_000), GasPrice(u128::MAX)).unwrap();
    let Err(error) = tx_simulator::launch(&simulator).await else {
        panic!("the simulator started without enough funds for its first cycle");
    };
    assert!(
        matches!(&error, RunError::Io(io_error)
            if io_error.kind() == std::io::ErrorKind::InvalidInput),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "the worker balance cannot cover the first simulator cycle at this minimum price"
    );
}
