//! A reorg takes a proven range from under a running prover, and the prover resumes from the
//! chain proof it kept at the range end before the fork: it proves the new branch's range
//! onto it, and never goes back below that end (design §8.6).
//!
//! Three producers share a first stretch of chain, with payments in it, which the prover proves.
//! The first producer then stops, so the other two stand apart. One, with a miner and the
//! transaction simulator, makes branch A, which the prover's node follows and the prover proves.
//! The other then mines branch B, with no payment, until it is longer, and only then is the
//! prover's node told of it: the node switches to B and drops the range of A. The transaction
//! simulator then pays on B, and the prover proves that range.
//!
//! The node holds no chain proof at the end its proven chain goes back to: its proof
//! ended on A and went with it. Only the proof the prover kept there lets it go on without
//! proving the first stretch again; had it none, it would take its node's proven chain back
//! to genesis, which the test watches for.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::Digest;
use starknet_pq_net::service::NodeHandle;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::node::ProvenEndProof;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_proof_verifier::{AuthorizationVerifier, ProofFormat};
use starknet_pq_prover::chain_prover::ChainProver;
use starknet_pq_prover::range_policy::RangePolicy;
use starknet_pq_prover::worker_pool::WorkerPool;
use starknet_pq_prover::worker_process::{WorkerConfig, run_worker};
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulator, TxSimulatorConfig};

/// Expected hashes per block: the miner is unoptimized in tests, so a block every few hundred
/// milliseconds.
const TEST_DIFFICULTY: u64 = 100_000;
const WAIT: Duration = Duration::from_secs(300);
const FORMAT: ProofFormat = ProofFormat::InsecureTest;
const PAYMENT_INTERVAL: Duration = Duration::from_secs(2);
/// Blocks branch B must be ahead of branch A by before the prover's node is told of it.
const LEAD: u64 = 3;

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_45"),
    difficulty: TEST_DIFFICULTY,
    fee_params: DEFAULT_FEE_PARAMS,
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A producer when `produce_blocks`, or else a node that does not mine or keep a pool.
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
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// The transaction simulator, which dials `peers` and pays every [`PAYMENT_INTERVAL`]. Its two
/// accounts have keys of the two schemes the proofs cover, so every transaction is proven.
fn tx_simulator_config(peers: Vec<SocketAddr>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            num_accounts: 2,
            payment_interval: PAYMENT_INTERVAL,
            seed: 5,
            ..SimulatorConfig::default()
        },
    }
}

async fn producer(peers: Vec<SocketAddr>) -> DevnetProducer {
    launch(&config(peers, true)).await.unwrap()
}

/// A miner on the mining calls of `producer`, whose blocks pay the address of `producer_id`.
async fn miner_of(producer: &DevnetProducer, producer_id: u64) -> LocalMiner {
    LocalMiner::launch(producer, reward_address(producer_id))
        .await
        .unwrap()
}

async fn tx_simulator_of(producer: SocketAddr) -> TxSimulator {
    tx_simulator::launch(&tx_simulator_config(vec![producer]))
        .await
        .unwrap()
}

/// Polls `check` until it returns `true`, failing after [`WAIT`] with the step's name.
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

/// The blocks of the node's chain that hold transactions, in chain order, each with its
/// height and the entries of its transactions.
async fn blocks_with_txs(
    handle: &NodeHandle,
) -> Vec<(BlockHash, Height, Vec<TaggedAuthorizationEntry>)> {
    let head = handle.head().await.unwrap();
    let mut blocks = Vec::new();
    for height in 1..=head.height.0 {
        let block_hash = handle.main_chain_at(Height(height)).await.unwrap().unwrap();
        let transactions = handle
            .block_transactions(block_hash)
            .await
            .unwrap()
            .expect("a node that verified signatures holds them");
        if !transactions.is_empty() {
            // The sender's one key, then, for a transfer its guardian co-signs, the
            // guardian's.
            let entries = transactions
                .iter()
                .flat_map(|transaction| {
                    let tx_hash = transaction.tx_hash(PARAMS.chain_id);
                    transaction
                        .authorization
                        .entries()
                        .map(move |(_, signature)| TaggedAuthorizationEntry {
                            entry: AuthorizationEntry {
                                tx_hash,
                                key_hash: signature.public_key().key_hash(),
                            },
                            scheme: signature.scheme(),
                        })
                })
                .collect();
            blocks.push((block_hash, Height(height), entries));
        }
    }
    blocks
}

/// Waits until `node` holds the head of `producer`, whose pool is empty, with a block above
/// the last one that holds transactions: the transactions so far are fixed and deep enough
/// to prove. Returns the last block with transactions.
async fn settled(what: &str, node: &NodeHandle, producer: &NodeHandle) -> (BlockHash, Height) {
    wait_for(what, || async {
        let head = node.head().await.unwrap();
        let last = blocks_with_txs(node).await.last().map(|block| block.0);
        producer.pool_size().await.unwrap() == 0
            && head.hash == producer.head().await.unwrap().hash
            && last.is_some_and(|last| last != head.hash)
    })
    .await;
    let (block_hash, height, _) = blocks_with_txs(node)
        .await
        .pop()
        .expect("a block with transactions");
    (block_hash, height)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Generating proofs takes minutes on a CI runner."]
async fn a_prover_resumes_from_the_chain_proof_it_kept_at_the_range_end_before_a_fork() {
    // The first stretch: one producer mines, two follow it, and so does the prover's node.
    let first = producer(vec![]).await;
    let first_addr = first.handle().local_addr().unwrap();
    let first_miner = miner_of(&first, 1).await;
    let on_a = producer(vec![first_addr]).await;
    let a_addr = on_a.handle().local_addr().unwrap();
    let on_b = producer(vec![first_addr]).await;
    let b_addr = on_b.handle().local_addr().unwrap();
    let node = launch(&DevnetConfig {
        proof_format: Some(FORMAT),
        ..config(vec![first_addr, a_addr], false)
    })
    .await
    .unwrap();
    let handle = node.handle().clone();

    let pool = WorkerPool::listen(SocketAddr::from(([127, 0, 0, 1], 0)), FORMAT.tag())
        .await
        .unwrap();
    let worker_config = WorkerConfig {
        prover: pool.local_addr().to_string(),
        format: FORMAT,
        redial_interval: Duration::from_millis(200),
    };
    let worker = tokio::spawn(async move { run_worker(&worker_config).await });
    let prover = tokio::spawn(
        ChainProver {
            chain_id: PARAMS.chain_id,
            handle: handle.clone(),
            pool,
            // One range per block with transactions, each taken once a block is above it.
            policy: RangePolicy {
                max_signatures: 1,
                max_blocks: 1,
                depth: 1,
            },
            format: FORMAT,
            max_ranges_in_flight: 4,
            // Far more than the test's chain: every chain proof is kept.
            reorg_depth: 10_000,
            poll_interval: Duration::from_millis(100),
            failure_backoff: Duration::from_secs(1),
        }
        .run(),
    );
    let proven_to = |end: BlockHash| {
        let handle = handle.clone();
        let (prover, worker) = (&prover, &worker);
        async move {
            assert!(!prover.is_finished(), "the prover loop stopped");
            assert!(!worker.is_finished(), "the proving worker stopped");
            handle.proven_head().await.unwrap().end == end
        }
    };

    let tx_simulator = tx_simulator_of(first_addr).await;
    wait_for("a payment in a block of the first stretch", || async {
        !blocks_with_txs(&handle).await.is_empty()
    })
    .await;
    tx_simulator.shutdown().await;
    let (fork_end, fork_end_height) =
        settled("the first stretch to settle", &handle, first.handle()).await;
    wait_for("the first stretch to be proven", || proven_to(fork_end)).await;

    // The first producer stops with every node on its head: from here the other two stand
    // apart, each knowing the first stretch and nothing of the other.
    first_miner.shutdown().await;
    wait_for("every node on the first stretch's head", || async {
        let head = first.handle().head().await.unwrap().hash;
        on_a.handle().head().await.unwrap().hash == head
            && on_b.handle().head().await.unwrap().hash == head
            && handle.head().await.unwrap().hash == head
    })
    .await;
    let fork_height = first.handle().head().await.unwrap().height;
    assert!(fork_height > fork_end_height);
    first.shutdown().await;

    // Branch A, with a payment, which the prover's node follows and the prover proves.
    let a_miner = miner_of(&on_a, 2).await;
    let a_tx_simulator = tx_simulator_of(a_addr).await;
    wait_for("a payment in a block of branch A", || async {
        blocks_with_txs(&handle)
            .await
            .last()
            .is_some_and(|(_, height, _)| *height > fork_height)
    })
    .await;
    a_tx_simulator.shutdown().await;
    let (a_end, a_end_height) = settled("branch A to settle", &handle, on_a.handle()).await;
    wait_for("branch A to be proven", || proven_to(a_end)).await;
    a_miner.shutdown().await;

    // Branch B grows longer, unseen by the prover's node.
    let b_miner = miner_of(&on_b, 3).await;
    wait_for("branch B to be longer than branch A", || async {
        let a_height = handle.head().await.unwrap().height;
        on_b.handle().head().await.unwrap().height.0 >= a_height.0 + LEAD
    })
    .await;

    // From here the lowest end of the node's proven chain is watched.
    let lowest_proven_end = Arc::new(AtomicU64::new(a_end_height.0));
    let watching = {
        let (handle, lowest_proven_end) = (handle.clone(), Arc::clone(&lowest_proven_end));
        tokio::spawn(async move {
            while let Ok(proven_head) = handle.proven_head().await {
                lowest_proven_end.fetch_min(proven_head.end_height.0, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };

    // The node learns of B and switches to it: the range of A goes, and the proven chain
    // ends where it did before A, at a block where the node holds no chain proof.
    handle.add_static_peer(b_addr).await.unwrap();
    wait_for("the prover's node to switch to branch B", || async {
        handle.main_chain_at(a_end_height).await.unwrap() != Some(a_end)
    })
    .await;
    wait_for(
        "the proven chain to go back to the range end before the fork",
        || proven_to(fork_end),
    )
    .await;
    assert_eq!(
        handle.proven_end_proof().await.unwrap(),
        ProvenEndProof::NotHeld
    );

    // A payment on B, which the prover proves onto the chain proof it kept.
    let b_tx_simulator = tx_simulator_of(b_addr).await;
    wait_for("a payment in a block of branch B", || async {
        blocks_with_txs(&handle)
            .await
            .last()
            .is_some_and(|(_, height, _)| *height > fork_height)
    })
    .await;
    b_tx_simulator.shutdown().await;
    let (b_end, _) = settled("branch B to settle", &handle, on_b.handle()).await;
    wait_for("branch B to be proven", || proven_to(b_end)).await;

    // The proven chain never ended below the range end before the fork: nothing of the first
    // stretch was proven again.
    watching.abort();
    assert_eq!(
        lowest_proven_end.load(Ordering::Relaxed),
        fork_end_height.0,
        "the lowest end of the proven chain since the fork"
    );
    // And the chain proof is the one of the chain the node is on: the first stretch's ranges
    // and B's, folded in chain order.
    let verifier = AuthorizationVerifier::of_format(FORMAT);
    let digests: Vec<Digest> = blocks_with_txs(&handle)
        .await
        .iter()
        .map(|(_, _, entries)| verifier.list_output(entries).expect("entries"))
        .collect();
    let output = verifier.chain_output(&digests).expect("ranges");
    let ProvenEndProof::Held(chain_proof) = handle.proven_end_proof().await.unwrap() else {
        panic!("a chain proof at the proven chain's end");
    };
    assert_eq!(chain_proof.last, b_end);
    assert_eq!(chain_proof.output.0, output.0);
    assert_eq!(
        verifier.verify_output(chain_proof.proof.as_slice(), &output),
        Ok(())
    );

    prover.abort();
    worker.abort();
    node.shutdown().await;
    b_miner.shutdown().await;
    on_a.shutdown().await;
    on_b.shutdown().await;
}
