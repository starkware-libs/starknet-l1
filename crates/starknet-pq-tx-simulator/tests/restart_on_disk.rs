//! A producer and the transaction simulator that keep their tables on disk are stopped and started
//! again: the producer comes back with the head and the account state it stopped at, without a peer
//! to sync from, and that state is what a new node computes by validating the stored chain; then
//! the two continue the chain. A data directory of another network is refused. And the order in
//! which processes start does not matter. The transaction simulator's payments resume when the one
//! producer it knows comes back on its address.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FundedAccounts, SeedSource, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::Address;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::{AccountRecord, ChainHead};
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_storage::storage_engine::StorageEngine;
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulator, TxSimulatorConfig};
use tempfile::TempDir;

const PRODUCER: u64 = 1;
const OTHER_PRODUCER: u64 = 2;
const WAIT: Duration = Duration::from_secs(120);

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_44"),
    // Keep block production slower than peer sync even under release optimizations.
    difficulty: if cfg!(debug_assertions) {
        100_000
    } else {
        4_000_000
    },
    fee_params: DEFAULT_FEE_PARAMS,
    // One scheme: the refusal below needs one other than SLH-DSA-SHA2-128s.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// Where a node keeps its chain: a data directory, and the engine of the database in it.
type OnDisk<'a> = (&'a Path, StorageEngine);

/// A node that keeps a pool and does not mine or pay, `on_disk` if given.
fn config(peers: Vec<SocketAddr>, on_disk: Option<OnDisk<'_>>) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: false,
        data_dir: on_disk.map(|(data_dir, _)| data_dir.to_path_buf()),
        storage_engine: on_disk.map(|(_, engine)| engine).unwrap_or_default(),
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

fn producer_config(on_disk: OnDisk<'_>) -> DevnetConfig {
    DevnetConfig {
        produce_blocks: true,
        ..config(vec![], Some(on_disk))
    }
}

/// The transaction simulator, which dials `producer` and keeps its chain `on_disk` if given.
fn tx_simulator_config(producer: SocketAddr, on_disk: Option<OnDisk<'_>>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: DevnetConfig {
            relay_txs: false,
            ..config(vec![producer], on_disk)
        },
        simulator: SimulatorConfig {
            num_accounts: 8,
            payment_interval: Duration::from_millis(500),
            seed: 1,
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

/// The head and the records of the funded accounts and the producer's reward account. Only
/// for a node whose head stands still.
async fn snapshot(
    node: &DevnetProducer,
    devnet_accounts: &FundedAccounts,
) -> (ChainHead, Vec<AccountRecord>) {
    let head = node.handle().head().await.unwrap();
    let mut accounts = Vec::new();
    for index in 0..devnet_accounts.len() {
        let address = devnet_accounts.address(index);
        accounts.push(node.handle().account(address).await.unwrap());
    }
    for index in 0..8 {
        let address = PARAMS.worker_key(&SeedSource::Public, 0, index).address();
        accounts.push(node.handle().account(address).await.unwrap());
    }
    accounts.push(
        node.handle()
            .account(reward_address(PRODUCER))
            .await
            .unwrap(),
    );
    assert_eq!(node.handle().head().await.unwrap(), head);
    (head, accounts)
}

fn confirmed(tx_simulator: &TxSimulator) -> u64 {
    tx_simulator.stats().confirmed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_producer_continues_from_its_stored_head_and_state_on_redb() {
    check_a_restarted_producer(StorageEngine::Redb).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_producer_continues_from_its_stored_head_and_state_on_rocksdb() {
    check_a_restarted_producer(StorageEngine::RocksDb).await;
}

async fn check_a_restarted_producer(engine: StorageEngine) {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let directory = TempDir::new().unwrap();
    let producer_path = directory.path().join("producer");
    let tx_simulator_path = directory.path().join("tx-simulator");
    let producer_dir = (producer_path.as_path(), engine);
    let tx_simulator_dir = (tx_simulator_path.as_path(), engine);

    // First run: the producer's blocks, which a miner mines, hold the transaction simulator's
    // payments.
    let producer = launch(&producer_config(producer_dir)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(PRODUCER))
        .await
        .unwrap();
    let tx_simulator =
        tx_simulator::launch(&tx_simulator_config(producer_addr, Some(tx_simulator_dir)))
            .await
            .unwrap();
    wait_for("payments in blocks", || async {
        confirmed(&tx_simulator) >= 5 && producer.handle().head().await.unwrap().height >= Height(5)
    })
    .await;
    let seen_head = producer.handle().head().await.unwrap();
    let num_confirmed = confirmed(&tx_simulator);
    tx_simulator.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;

    // Second run, alone and without mining: the head and the state come from the disk.
    let restarted = launch(&config(vec![], Some(producer_dir))).await.unwrap();
    let (head, accounts) = snapshot(&restarted, &devnet_accounts).await;
    assert!(
        head.height >= seen_head.height,
        "{head:?} is behind {seen_head:?}"
    );
    // The status reports the stored chain before any new block arrives.
    let status = restarted.status().await.unwrap();
    assert_eq!((status.height, status.head), (head.height, head.hash));
    assert!(status.blocks_with_txs >= 1, "{status}");
    assert!(
        restarted
            .handle()
            .header(seen_head.hash)
            .await
            .unwrap()
            .is_some(),
        "the head seen before the stop is not stored"
    );
    // The transaction simulator's node had the producer's chain or a prefix of it, so the stored
    // state holds every transaction the transaction simulator saw confirmed, each of which raised
    // its account's nonce by one. They need not be of different accounts: an account's urgent order
    // goes before the other accounts' turns.
    let num_transactions: u64 = accounts[devnet_accounts.len()..]
        .iter()
        .map(|record| *record.nonce)
        .sum();
    assert!(
        num_transactions >= num_confirmed,
        "the payments are not in the stored state: the nonces add up to {num_transactions}, \
         and the transaction simulator saw {num_confirmed} confirmed"
    );
    let reward_account = accounts.last().unwrap();
    assert!(
        reward_account.balance.0 > 0,
        "the rewards are not in the stored state"
    );

    // A new node in memory syncs the stored chain from it, validates every block, and arrives
    // at the same state: what was stored is the state of the stored chain.
    let restarted_addr = restarted.handle().local_addr().unwrap();
    let verifier = launch(&config(vec![restarted_addr], None)).await.unwrap();
    wait_for("the new node syncing the stored chain", || async {
        verifier.handle().head().await.unwrap() == head
    })
    .await;
    assert_eq!(
        snapshot(&verifier, &devnet_accounts).await,
        (head, accounts.clone())
    );
    verifier.shutdown().await;
    restarted.shutdown().await;

    // Third run: the same again from the disk, then the producer and the transaction simulator
    // continue.
    let producer = launch(&producer_config(producer_dir)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(PRODUCER))
        .await
        .unwrap();
    let tx_simulator =
        tx_simulator::launch(&tx_simulator_config(producer_addr, Some(tx_simulator_dir)))
            .await
            .unwrap();
    // The transaction simulator's node kept its own copy of the chain, at most a block behind the
    // producer's.
    assert!(tx_simulator.handle().head().await.unwrap().height + 1 >= seen_head.height);
    wait_for("the chain and the payments continuing", || async {
        let now = producer.handle().head().await.unwrap();
        now.height >= Height(head.height.0 + 3)
            && tx_simulator.handle().head().await.unwrap().height >= Height(head.height.0 + 3)
            && confirmed(&tx_simulator) >= 3
    })
    .await;
    // The continued chain is on top of the stored one.
    assert!(producer.handle().header(head.hash).await.unwrap().is_some());
    tx_simulator.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;

    // The directory belongs to this network.
    let other_network = DevnetConfig {
        params: ChainParams {
            chain_id: ChainId::from_static("OTHER"),
            ..PARAMS
        },
        ..config(vec![], Some(producer_dir))
    };
    let Err(error) = launch(&other_network).await else {
        panic!("a data directory of another network was accepted");
    };
    assert!(error.to_string().contains("another network"), "{error}");
    // And to this signature scheme, which the genesis block covers.
    let other_scheme = DevnetConfig {
        params: ChainParams {
            schemes: SchemeSet::single(SignatureScheme::SlhDsaSha2_128s),
            ..PARAMS
        },
        ..config(vec![], Some(producer_dir))
    };
    let Err(error) = launch(&other_scheme).await else {
        panic!("a data directory of another signature scheme was accepted");
    };
    assert!(error.to_string().contains("another network"), "{error}");
    // And to the rule its targets follow: this chain's difficulty is fixed, and a run that
    // adjusts it would reject the chain's own blocks after the first.
    let adjusted = DevnetConfig {
        params: ChainParams {
            difficulty_half_life_blocks: Some(60),
            ..PARAMS
        },
        ..config(vec![], Some(producer_dir))
    };
    let Err(error) = launch(&adjusted).await else {
        panic!("a data directory of a fixed difficulty was accepted by a run that adjusts it");
    };
    assert!(error.to_string().contains("other parameters"), "{error}");
    assert!(
        error.to_string().contains("difficulty-half-life-secs=600"),
        "{error}"
    );
    // None of the refusals changed what the directory is bound to.
    launch(&config(vec![], Some(producer_dir)))
        .await
        .unwrap()
        .shutdown()
        .await;
}

/// The head and the account records of two nodes at a moment when both are on the same head.
async fn common_snapshot(
    first: &DevnetProducer,
    second: &DevnetProducer,
    devnet_accounts: &FundedAccounts,
) -> (ChainHead, Vec<AccountRecord>, Vec<AccountRecord>) {
    let workers: Vec<_> = (0..8)
        .map(|index| PARAMS.worker_key(&SeedSource::Public, 0, index).address())
        .collect();
    let started = Instant::now();
    loop {
        let before = first.handle().head().await.unwrap();
        let (second_head, second_accounts) =
            moving_snapshot(second, devnet_accounts, &workers).await;
        let (first_head, first_accounts) = moving_snapshot(first, devnet_accounts, &workers).await;
        if before == first_head && first_head == second_head {
            return (first_head, first_accounts, second_accounts);
        }
        assert!(
            started.elapsed() < WAIT,
            "the two nodes never shared a head"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// [`snapshot`] of a node whose head moves: read again until the head stood still meanwhile.
async fn moving_snapshot(
    node: &DevnetProducer,
    devnet_accounts: &FundedAccounts,
    workers: &[Address],
) -> (ChainHead, Vec<AccountRecord>) {
    loop {
        let head = node.handle().head().await.unwrap();
        let mut accounts = Vec::new();
        for index in 0..devnet_accounts.len() {
            let address = devnet_accounts.address(index);
            accounts.push(node.handle().account(address).await.unwrap());
        }
        for &address in workers {
            accounts.push(node.handle().account(address).await.unwrap());
        }
        for producer_id in [PRODUCER, OTHER_PRODUCER] {
            let address = reward_address(producer_id);
            accounts.push(node.handle().account(address).await.unwrap());
        }
        if node.handle().head().await.unwrap() == head {
            return (head, accounts);
        }
    }
}

/// A producer on disk is stopped and started again on its address while another producer keeps
/// mining: it comes back at its stored head or later, catches up, mines again, and the two agree
/// on the account state. The transaction simulator knows only the restarted producer: it has
/// nobody to send to while it is down, dials it again, and its payments are included again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_restarted_while_another_mines_catches_up_and_mines_again() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let directory = TempDir::new().unwrap();
    let restarted_dir = directory.path().join("restarted");

    let running = launch(&DevnetConfig {
        produce_blocks: true,
        ..config(vec![], None)
    })
    .await
    .unwrap();
    let running_addr = running.handle().local_addr().unwrap();
    let on_disk = DevnetConfig {
        peers: vec![running_addr],
        ..producer_config((&restarted_dir, StorageEngine::default()))
    };
    let first_run = launch(&on_disk).await.unwrap();
    // The second run listens where the first did, for the transaction simulator to dial again.
    let on_disk = DevnetConfig {
        listen: first_run.handle().local_addr().unwrap(),
        ..on_disk
    };
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(on_disk.listen, None))
        .await
        .unwrap();
    // Each producer has a miner on its mining calls.
    let running_miner = LocalMiner::launch(&running, reward_address(OTHER_PRODUCER))
        .await
        .unwrap();
    let first_run_miner = LocalMiner::launch(&first_run, reward_address(PRODUCER))
        .await
        .unwrap();
    wait_for("both producers mining payments", || async {
        let status = first_run.status().await.unwrap();
        status.own_in_chain >= 2 && status.height >= Height(6) && confirmed(&tx_simulator) >= 3
    })
    .await;
    let stopped_at = first_run.handle().head().await.unwrap();
    first_run_miner.shutdown().await;
    first_run.shutdown().await;
    // A payment confirmed is one the wallet sent, so beyond this count only payments it sent
    // after the stop can be confirmed: none mined by the other producer meanwhile counts.
    let sent_before_restart = tx_simulator.stats().sent;

    // The chain goes on without it.
    wait_for("the other producer continuing alone", || async {
        running.handle().head().await.unwrap().height >= Height(stopped_at.height.0 + 5)
    })
    .await;

    let second_run = launch(&on_disk).await.unwrap();
    // Before anything else, it stands at least where it stopped.
    assert!(second_run.handle().head().await.unwrap().height >= stopped_at.height);
    let own_blocks_stored = second_run.status().await.unwrap().own_in_chain;
    // It is a new process: its miner starts with it.
    let second_run_miner = LocalMiner::launch(&second_run, reward_address(PRODUCER))
        .await
        .unwrap();
    let rejoined_at = running.handle().head().await.unwrap().height;
    wait_for(
        "the restarted producer mining on the common chain",
        || async {
            let status = second_run.status().await.unwrap();
            status.own_in_chain >= own_blocks_stored + 2
                && status.height >= Height(rejoined_at.0 + 3)
        },
    )
    .await;
    wait_for("payments included after the restart", || async {
        confirmed(&tx_simulator) >= sent_before_restart + 3
    })
    .await;
    let (head, running_accounts, restarted_accounts) =
        common_snapshot(&running, &second_run, &devnet_accounts).await;
    assert!(head.height > rejoined_at);
    assert_eq!(running_accounts, restarted_accounts);
    // The block it stopped at is still part of what it stores.
    assert!(
        second_run
            .handle()
            .header(stopped_at.hash)
            .await
            .unwrap()
            .is_some()
    );
    tx_simulator.shutdown().await;
    second_run_miner.shutdown().await;
    running_miner.shutdown().await;
    second_run.shutdown().await;
    running.shutdown().await;
}

/// The order in which the processes of a network start does not matter: a peer that is not
/// listening yet is dialed again until it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_starts_later_is_dialed_again() {
    // The early node's first dial reaches a listener that closes it, so that the connection
    // below can only come from a later dial.
    let first_dial_target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let late_addr = first_dial_target.local_addr().unwrap();
    let early = launch(&config(vec![late_addr], None)).await.unwrap();
    let (first_dial, _) = tokio::time::timeout(Duration::from_secs(30), first_dial_target.accept())
        .await
        .expect("the early node dials the late node's address")
        .unwrap();
    drop(first_dial);
    drop(first_dial_target);
    let late = launch(&DevnetConfig {
        listen: late_addr,
        ..config(vec![], None)
    })
    .await
    .unwrap();
    wait_for("the early node reaching the late one", || async {
        early.handle().num_peers().await.unwrap() == 1
            && late.handle().num_peers().await.unwrap() == 1
    })
    .await;
    early.shutdown().await;
    late.shutdown().await;
}
