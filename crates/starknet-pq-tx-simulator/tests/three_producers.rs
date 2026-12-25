//! Three producers on localhost, each with a miner on its mining calls, make one chain: their heads
//! converge, every main-chain block is one of theirs, more than one producer's blocks survive, the
//! fabricated transactions the transaction simulator's node sends end up in blocks on all of them,
//! the transaction simulator sees its delayed ones wait in the chain's queue, and applying those
//! blocks leaves all of them with the same account state.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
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
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};

/// Expected hashes per block. Tests run unoptimized but for the hash itself, so the miner's
/// one thread finds a block within a few hundred milliseconds.
const TEST_DIFFICULTY: u64 = 100_000;
/// Blocks every producer must see on the main chain before the checks. The chance that one
/// producer mined all of them is about `3 · 3^-20`.
const TARGET_HEIGHT: Height = Height(20);
const WAIT: Duration = Duration::from_secs(120);

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_42"),
    difficulty: TEST_DIFFICULTY,
    fee_params: DEFAULT_FEE_PARAMS,
    // One scheme: the test does not depend on it.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A producer when `produce_blocks`; otherwise the node of the network's transaction
/// simulator, which does not mine or keep a pool.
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

/// The network's transaction simulator, which dials `peers` and sends two payments a second.
fn tx_simulator_config(peers: Vec<SocketAddr>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            num_accounts: 8,
            payment_interval: Duration::from_millis(500),
            // Each account's payments go to one of the transaction simulator's two producers
            // only.
            split_accounts: true,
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

/// A producer's head and the records of the funded accounts and the three reward accounts,
/// read before and after to make sure the head did not move in between.
async fn snapshot(
    producer: &DevnetProducer,
    devnet_accounts: &FundedAccounts,
    workers: &[Address],
) -> (ChainHead, Vec<AccountRecord>) {
    loop {
        let head = producer.handle().head().await.unwrap();
        let mut accounts = Vec::new();
        for index in 0..devnet_accounts.len() {
            let address = devnet_accounts.address(index);
            accounts.push(producer.handle().account(address).await.unwrap());
        }
        for &address in workers {
            accounts.push(producer.handle().account(address).await.unwrap());
        }
        for producer_id in 1..=3 {
            let address = reward_address(producer_id);
            accounts.push(producer.handle().account(address).await.unwrap());
        }
        if producer.handle().head().await.unwrap() == head {
            return (head, accounts);
        }
    }
}

async fn all_heads_agree_at(producers: &[DevnetProducer], height: Height) -> bool {
    let mut heads = Vec::with_capacity(producers.len());
    for producer in producers {
        heads.push(producer.handle().head().await.unwrap());
    }
    heads.iter().all(|head| head.hash == heads[0].hash) && heads[0].height >= height
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_producers_converge_on_one_chain_and_one_state() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    let producer_0 = launch(&config(vec![], true)).await.unwrap();
    let addr_0 = producer_0.handle().local_addr().unwrap();
    let producer_1 = launch(&config(vec![addr_0], true)).await.unwrap();
    let addr_1 = producer_1.handle().local_addr().unwrap();
    let producer_2 = launch(&config(vec![addr_0, addr_1], true)).await.unwrap();
    let producers = [producer_0, producer_1, producer_2];
    // Each producer has a miner on its mining calls, which names the producer's own address.
    let mut miners = Vec::new();
    for (producer, producer_id) in producers.iter().zip(1..=3) {
        let miner = LocalMiner::launch(producer, reward_address(producer_id))
            .await
            .unwrap();
        miners.push(miner);
    }
    // The transaction simulator reaches the network through two of the producers; the third learns
    // the transactions from them.
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(vec![addr_0, addr_1]))
        .await
        .unwrap();

    wait_for("full mesh", || async {
        producers[0].handle().num_peers().await.unwrap() == 3
            && producers[1].handle().num_peers().await.unwrap() == 3
            && producers[2].handle().num_peers().await.unwrap() == 2
            && tx_simulator.handle().num_peers().await.unwrap() == 2
    })
    .await;
    wait_for("heads agreeing at the target height", || {
        all_heads_agree_at(&producers, TARGET_HEIGHT)
    })
    .await;
    wait_for("a block with transactions on every producer", || async {
        let mut all = true;
        for producer in &producers {
            all &= producer.chain_watch().await.blocks_with_txs() > 0;
        }
        all
    })
    .await;
    // No header says anything about the state: the producers agree on it because they applied
    // the same blocks. Read each one's head and accounts; at a moment when the heads agree, the
    // accounts must too.
    let workers: Vec<_> = (0..8)
        .map(|index| PARAMS.worker_key(&SeedSource::Public, 0, index).address())
        .collect();
    wait_for("the same state at the same head", || async {
        let mut snapshots = Vec::with_capacity(producers.len());
        for producer in &producers {
            snapshots.push(snapshot(producer, &devnet_accounts, &workers).await);
        }
        let same_head = snapshots
            .iter()
            .all(|(head, _)| head.hash == snapshots[0].0.hash);
        if same_head {
            assert!(
                snapshots
                    .iter()
                    .all(|(_, accounts)| *accounts == snapshots[0].1),
                "one head, different states"
            );
            let spent = snapshots[0].1.iter().any(|record| *record.nonce > 0);
            assert!(spent, "transactions were applied");
        }
        same_head
    })
    .await;

    // The waits above read each node's head. The chain watch follows the head in a task of its
    // own, so it reaches a height some time after the node does: wait for it as well.
    wait_for("every chain watch at the target height", || async {
        let mut all = true;
        for producer in &producers {
            all &= producer.chain_watch().await.height() >= TARGET_HEIGHT;
        }
        all
    })
    .await;
    for producer in &producers {
        let chain = producer.chain_watch().await;
        let height = chain.height();
        assert!(height >= TARGET_HEIGHT, "height {height}");
        // Every block came from one of the three producers, and not all from one.
        let per_producer: Vec<u64> = (1..=3)
            .map(|producer_id| chain.blocks_by(reward_address(producer_id)))
            .collect();
        assert_eq!(
            per_producer.iter().sum::<u64>(),
            height.0,
            "{per_producer:?}"
        );
        assert!(
            per_producer.iter().filter(|&&blocks| blocks > 0).count() >= 2,
            "{per_producer:?}"
        );
    }
    // The transaction simulator: its payments were included, and what it tracks is the chain's
    // state.
    wait_for(
        "the transaction simulator seeing its payments confirmed",
        || async { tx_simulator.stats().confirmed >= 3 },
    )
    .await;
    // The payments of every other account wait 10 minutes, longer than the test runs: the
    // transaction simulator, refreshing on each head, sees one included and waiting. The executor's
    // tests follow a delayed transfer to its release.
    wait_for(
        "the transaction simulator seeing a delayed payment wait",
        || async { tx_simulator.stats().waiting >= 1 },
    )
    .await;
    let tx_simulator_stats = tx_simulator.stats();
    assert_eq!(tx_simulator_stats.num_accounts, 8);
    assert!(
        tx_simulator_stats.sent >= tx_simulator_stats.confirmed,
        "{tx_simulator_stats}"
    );
    assert!(*tx_simulator_stats.balance > 0, "{tx_simulator_stats}");
    // Every producer pooled the transaction simulator's transactions, the one it is not connected
    // to included.
    for producer in &producers {
        let status = producer.status().await.unwrap();
        assert!(status.txs_pooled > 0, "{status}");
    }
    // The miners mined every block of the chain, and more when two candidates were mined on
    // one head.
    let mut own_blocks = 0;
    for producer in &producers {
        let status = producer.status().await.unwrap();
        own_blocks += status.own_in_chain;
    }
    assert!(own_blocks >= TARGET_HEIGHT.0, "{own_blocks}");
    // A miner counts a proof once the producer's answer reaches it, after the block is stored.
    wait_for(
        "the miners to count the proofs of the chain's blocks",
        || async {
            let proofs_accepted: u64 = miners
                .iter()
                .map(|miner| miner.status().proofs_accepted)
                .sum();
            proofs_accepted >= own_blocks
        },
    )
    .await;
    let mut proofs_accepted = 0;
    for miner in &miners {
        let status = miner.status();
        assert_eq!(status.proofs_refused, 0, "{status}");
        assert!(status.hashes >= status.proofs_accepted, "{status}");
        proofs_accepted += status.proofs_accepted;
    }
    assert!(
        proofs_accepted >= own_blocks,
        "{proofs_accepted} of {own_blocks}"
    );
    tx_simulator.shutdown().await;
    for miner in miners {
        miner.shutdown().await;
    }
    for producer in producers {
        producer.shutdown().await;
    }
}
