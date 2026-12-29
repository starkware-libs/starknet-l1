//! Independent instances bootstrap through one source and resize without changing genesis.

use starknet_pq_proof_verifier::ProofFormat;
use std::fs;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, FUNDED_BALANCE, FundedAccounts,
    SeedSource, reward_address, simulator_index,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_devnet_accounts::{funded_account, funded_seed};
use starknet_pq_key_file::AccountKeyFile;
use starknet_pq_ledger_core::{
    Amount, DomainTag, FeeParams, GasPrice, SignatureScheme, SigningKey, UNIT_DECIMALS,
};
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::storage::AccountRecord;
use starknet_pq_p2p::transaction::Nonce;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_producer::runner::RunError;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulator, TxSimulatorConfig};
use tempfile::tempdir;
use zeroize::Zeroizing;

const WAIT: Duration = Duration::from_secs(120);
/// What the source gives each distributor: 1,000,000 STRK.
const DISTRIBUTOR_BALANCE: Amount = Amount(1_000_000 * 10_u128.pow(UNIT_DECIMALS));
const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_46"),
    // Tests run unoptimized but for the hash itself: a block every few hundred milliseconds.
    difficulty: 100_000,
    fee_params: DEFAULT_FEE_PARAMS,
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A producer when `produce_blocks`; otherwise the node of a transaction simulator.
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

/// The transaction simulator of instance `id`, which dials `peers`.
fn tx_simulator_config(peers: Vec<SocketAddr>, id: u32) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            id,
            num_accounts: 3,
            settings: None,
            payment_interval: Duration::from_millis(500),
            split_accounts: false,
            seed: 3,
            source_key_file: None,
        },
    }
}

/// The key of the devnet's genesis account `index`: 0 is the faucet, 1 the simulator's source.
fn genesis_key(index: u64) -> AccountKeyFile {
    let (scheme, scheme_index) = funded_account(index);
    AccountKeyFile::from_seed(scheme, &funded_seed(PARAMS.chain_id, scheme_index, scheme))
        .expect("funded_seed gives a seed of the scheme's length")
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
    set_load(3, 2, 8);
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
            nonce: Nonce(0),
            ..AccountRecord::default()
        }
    );

    set_load(0, 0, 1);
    wait_for(&first, 0, 4).await;
    let before = first.stats();
    fs::write(&path, "{").unwrap();
    // A bad reload must not resume a paused simulator.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(first.stats().sent, before.sent);
    let new_worker = PARAMS.worker_key(&SeedSource::Public, 1, 4).address();
    assert_eq!(
        producer.handle().account(new_worker).await.unwrap(),
        AccountRecord::default()
    );
    set_load(5, 3, 2);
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
    // At 0.002 STRK per gas, the first policy installation alone costs over 1,000 STRK.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_simulator_with_a_source_key_funds_no_account_anyone_can_derive() {
    let producer = launch(&config(vec![], true)).await.unwrap();
    let address = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let directory = tempdir().unwrap();
    let path = directory.path().join("source-key");
    let source_key = genesis_key(1);
    fs::write(&path, source_key.to_line().as_bytes()).unwrap();
    let mut simulator_config = tx_simulator_config(vec![address], 1);
    simulator_config.simulator.source_key_file = Some(path);
    let simulator = tx_simulator::launch(&simulator_config).await.unwrap();
    wait_for(&simulator, 3, 4).await;

    let source = source_key.signing_key().address();
    assert_eq!(
        producer.handle().account(source).await.unwrap().nonce,
        Nonce(1)
    );
    let seeds = SeedSource::Secret(Zeroizing::new(source_key.seed().to_vec()));
    for index in 0..3 {
        let worker = PARAMS.worker_key(&seeds, 1, index).address();
        let record = producer.handle().account(worker).await.unwrap();
        assert!(record.balance > Amount(0), "worker {index} has no funds");
        let public_worker = PARAMS.worker_key(&SeedSource::Public, 1, index).address();
        assert_eq!(
            producer.handle().account(public_worker).await.unwrap(),
            AccountRecord::default(),
            "worker {index}"
        );
    }
    // The money passed through the secret distributors, not those anyone can derive. They are of
    // the first scheme.
    let [scheme, ..] = SignatureScheme::ALL;
    let distributor = |seeds: &SeedSource, index| {
        let seed = seeds.seed(
            DomainTag::new("SNPQ/DEVNET-DISTRIBUTOR/v0"),
            PARAMS.chain_id,
            simulator_index(1, index),
            scheme,
        );
        SigningKey::from_seed(scheme, &seed).unwrap().address()
    };
    for index in 0..16 {
        let record = producer
            .handle()
            .account(distributor(&seeds, index))
            .await
            .unwrap();
        // Distributor 0 paid the three workers, and the others paid nobody.
        if index == 0 {
            assert!(
                (Amount(1)..DISTRIBUTOR_BALANCE).contains(&record.balance),
                "distributor 0 has {:?}",
                record.balance
            );
        } else {
            assert_eq!(record.balance, DISTRIBUTOR_BALANCE, "distributor {index}");
        }
        assert_eq!(
            producer
                .handle()
                .account(distributor(&SeedSource::Public, index))
                .await
                .unwrap(),
            AccountRecord::default(),
            "distributor {index}"
        );
    }
    simulator.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}

#[tokio::test]
async fn a_simulator_with_another_account_s_key_stops_before_it_opens_storage() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("source-key");
    let faucet_key = genesis_key(0);
    fs::write(&path, faucet_key.to_line().as_bytes()).unwrap();
    let data_dir = directory.path().join("data");
    let mut simulator_config = tx_simulator_config(vec![], 1);
    simulator_config.node.data_dir = Some(data_dir.clone());
    simulator_config.simulator.source_key_file = Some(path);
    let Err(error) = tx_simulator::launch(&simulator_config).await else {
        panic!("the simulator started with the faucet's key");
    };
    assert_eq!(
        error.to_string(),
        format!(
            "the source key file holds the key of {}, but this network's genesis funds the \
             simulator at {}",
            faucet_key.signing_key().address(),
            genesis_key(1).signing_key().address()
        )
    );
    assert!(!data_dir.exists());
}
