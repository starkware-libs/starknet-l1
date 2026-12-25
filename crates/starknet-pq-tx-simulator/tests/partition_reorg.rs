//! A producer that followed one producer meets a heavier chain mined apart from it and switches:
//! the switch is counted once, at the full depth of the abandoned chain; the abandoned
//! blocks are reverted, which takes the account state back to genesis before the new chain is
//! applied; their transactions return to its pool; and it follows the new chain from then on.
//!
//! The partition is made deterministic by shutting the first producer down before the
//! second one is started, so the follower's chain stands still while the heavier one grows.
//! Each side has its own miner, on the mining calls of that side's producer.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_ledger_core::Amount;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_devnet::chain_params::{
    BLOCK_REWARD, ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FUNDED_BALANCE, FundedAccounts,
    SeedSource, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::AccountRecord;
use starknet_pq_p2p::transaction::{Nonce, SignatureScheme};
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};

/// Expected hashes per block per producer; see `three_producers.rs`.
const TEST_DIFFICULTY: u64 = 100_000;
/// Blocks of the first producer the follower must hold before the partition.
const STALE_BLOCKS: Height = Height(3);
/// Blocks the second producer must be ahead by; one would do, since every block carries the
/// same work, but the lead is read before the connection and the producer keeps mining.
const LEAD: u64 = 3;
const FIRST_PRODUCER: u64 = 1;
const SECOND_PRODUCER: u64 = 2;
const WAIT: Duration = Duration::from_secs(120);

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_43"),
    difficulty: TEST_DIFFICULTY,
    fee_params: DEFAULT_FEE_PARAMS,
    // One scheme: the test does not depend on it.
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A node that keeps a pool: a producer when `produce_blocks`, a relay otherwise.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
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

/// The records of `devnet_accounts`, which the genesis state funds, as `producer` holds them.
async fn funded_accounts(
    producer: &DevnetProducer,
    devnet_accounts: &FundedAccounts,
) -> Vec<AccountRecord> {
    let mut accounts = Vec::new();
    for index in 0..devnet_accounts.len() {
        let address = devnet_accounts.address(index);
        accounts.push(producer.handle().account(address).await.unwrap());
    }
    accounts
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_follower_switches_to_a_heavier_chain_mined_apart_and_reverts_its_state() {
    let devnet_accounts = FundedAccounts::new(&PARAMS);
    // The first producer mines the transaction simulator's transactions; the follower relays and
    // holds its chain.
    let first_producer = launch(&config(vec![], true)).await.unwrap();
    let first_addr = first_producer.handle().local_addr().unwrap();
    let first_miner = LocalMiner::launch(&first_producer, reward_address(FIRST_PRODUCER))
        .await
        .unwrap();
    let follower = launch(&config(vec![first_addr], false)).await.unwrap();
    let tx_simulator = tx_simulator::launch(&TxSimulatorConfig {
        node: DevnetConfig {
            relay_txs: false,
            ..config(vec![first_addr], false)
        },
        simulator: SimulatorConfig {
            num_accounts: 32,
            payment_interval: Duration::from_millis(500),
            seed: 2,
            ..SimulatorConfig::default()
        },
    })
    .await
    .unwrap();
    let worker = PARAMS.worker_key(&SeedSource::Public, 0, 0).address();
    wait_for("the follower applying a worker payment", || async {
        follower.chain_watch().await.height() >= STALE_BLOCKS
            && follower.handle().account(worker).await.unwrap().nonce > Nonce(0)
    })
    .await;

    // Partition: the transaction simulator, the first producer and its miner go away and the
    // follower's chain stands still.
    tx_simulator.shutdown().await;
    first_miner.shutdown().await;
    first_producer.shutdown().await;
    wait_for("the follower losing its peer", || async {
        follower.handle().num_peers().await.unwrap() == 0
    })
    .await;
    // The service handles or drops what it read from a peer before it reports the peer gone,
    // and the node ignores a peer it no longer has, so the follower's head no longer moves. The
    // chain watch follows the head on its own task, so it is waited for.
    let stale_height = follower.handle().head().await.unwrap().height;
    wait_for("the chain watch reaching the follower's head", || async {
        follower.chain_watch().await.height() == stale_height
    })
    .await;
    let stale_status = follower.status().await.unwrap();
    assert_eq!(stale_status.num_reorgs, 0);
    assert_eq!(
        follower
            .chain_watch()
            .await
            .blocks_by(reward_address(FIRST_PRODUCER)),
        stale_height.0
    );
    // The follower applied the stale blocks: funded accounts spent, and the first producer was
    // paid for every block.
    let stale_accounts = funded_accounts(&follower, &devnet_accounts).await;
    assert!(stale_accounts.iter().any(|record| *record.nonce > 0));
    let first_reward = follower
        .handle()
        .account(reward_address(FIRST_PRODUCER))
        .await
        .unwrap();
    // The constant reward for every block, and the heads of the transactions on top.
    assert!(*first_reward.balance > *BLOCK_REWARD * u128::from(stale_height.0));

    // The second producer mines a heavier chain on its own, without transactions.
    let second_producer = launch(&config(vec![], true)).await.unwrap();
    let second_addr = second_producer.handle().local_addr().unwrap();
    let second_miner = LocalMiner::launch(&second_producer, reward_address(SECOND_PRODUCER))
        .await
        .unwrap();
    wait_for("the second producer's lead", || async {
        second_producer.chain_watch().await.height() >= stale_height.plus(LEAD)
    })
    .await;
    assert_eq!(second_producer.chain_watch().await.blocks_with_txs(), 0);

    // The follower meets the heavier chain and switches to it.
    follower.handle().add_candidate(second_addr).await.unwrap();
    wait_for("the switch", || async {
        follower.chain_watch().await.num_reorgs() == 1
    })
    .await;
    let switched_status = follower.status().await.unwrap();
    {
        let chain = follower.chain_watch().await;
        assert_eq!(chain.num_reorgs(), 1);
        assert_eq!(chain.max_reorg_depth(), stale_height.0);
        assert_eq!(chain.blocks_dropped(), stale_height.0);
        assert_eq!(chain.blocks_by(reward_address(FIRST_PRODUCER)), 0);
        assert_eq!(
            chain.blocks_by(reward_address(SECOND_PRODUCER)),
            chain.height().0
        );
        assert!(chain.height() > stale_height, "{}", chain.height());
    }
    // The stale blocks were reverted, each from its undo record: every
    // funded account is back at its genesis record, and the first producer's rewards are gone.
    // The new chain holds no transaction, and nothing announces returned ones, so it stays so.
    let genesis_record = AccountRecord {
        balance: FUNDED_BALANCE,
        nonce: Nonce(0),
        waiting_fees: Amount(0),
    };
    assert!(
        funded_accounts(&follower, &devnet_accounts)
            .await
            .iter()
            .all(|record| *record == genesis_record)
    );
    assert_eq!(
        follower
            .handle()
            .account(reward_address(FIRST_PRODUCER))
            .await
            .unwrap(),
        AccountRecord::default()
    );
    assert_eq!(
        follower.handle().account(worker).await.unwrap(),
        AccountRecord::default()
    );
    // The shared source can fund the distributors again. Workers have lost their funding.
    assert_eq!(switched_status.pool_size, 1, "{switched_status}");
    assert_eq!(switched_status.own_in_chain, 0);

    // From then on the follower tracks the second producer without further switches.
    let switched_height = follower.chain_watch().await.height();
    wait_for("the follower following the new chain", || async {
        let follower_head = follower.handle().head().await.unwrap();
        follower_head.height >= switched_height.plus(LEAD)
            && follower_head.hash == second_producer.handle().head().await.unwrap().hash
    })
    .await;
    assert_eq!(follower.chain_watch().await.num_reorgs(), 1);

    follower.shutdown().await;
    second_miner.shutdown().await;
    second_producer.shutdown().await;
}
