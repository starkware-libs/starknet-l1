//! A prover proves the authorizations of a devnet's chain and its node keeps the result: the
//! ranges and one chain proof, which the stable verifier accepts for the entries
//! of the chain's transactions.
//!
//! The accounts take the four signature schemes in turn, which the proofs all cover. A producer
//! and a miner make blocks, and the transaction simulator sends a few payments from accounts of
//! each and is then stopped, so the transactions are fixed while the chain goes on with empty
//! blocks. The prover's node follows the chain, verifying signatures. The prover proves under
//! the insecure test format on one proving worker that connects to it over localhost: one range
//! per block with a transaction (N = 1), each block taken once one block is above it (D = 1).
//! Blocks without one close no range.
//!
//! A false worker connects first, says of the first range it is given that it cannot be
//! proven, and leaves: the prover gives that range to the workers again and loses nothing
//! else. Another node, connected to the prover's, follows the chain by its signatures, asks
//! the prover's node for its proven ranges, and ends with the same proven chain; set to replace
//! the signatures a proof covers, it then holds the transactions without them. A node that
//! starts once the chain is proven syncs it from the proof, fetching the transactions without
//! their signatures and verifying none, and ends in the same state.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, FundedAccounts, SeedSource,
    reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::Digest;
use starknet_pq_net::service::{BlockParts, BlockSelector, NodeHandle};
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::node::ProvenHead;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::{BlocksKept, Retention};
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_proof_verifier::{AuthorizationVerifier, ProofFormat};
use starknet_pq_prover::chain_prover::ChainProver;
use starknet_pq_prover::range_policy::RangePolicy;
use starknet_pq_prover::worker_pool::WorkerPool;
use starknet_pq_prover::worker_process::{WorkerConfig, run_worker};
use starknet_pq_prover::worker_protocol::{
    JobId, MAX_PROVER_MESSAGE_BYTES, NotProvenReason, ProverMessage, WorkerMessage, read_message,
    write_message,
};
use starknet_pq_tx_simulator::simulator::SimulatorConfig;
use starknet_pq_tx_simulator::tx_simulator::{self, TxSimulatorConfig};
use tokio::net::TcpStream;

/// Expected hashes per block: the miner is unoptimized in tests, so a block every few hundred
/// milliseconds.
const TEST_DIFFICULTY: u64 = 100_000;
const WAIT: Duration = Duration::from_secs(300);
const FORMAT: ProofFormat = ProofFormat::InsecureTest;
/// Slow enough that the transaction simulator is stopped after a few payments.
const PAYMENT_INTERVAL: Duration = Duration::from_secs(2);
/// Payments in blocks before the transaction simulator is stopped: more than the workers,
/// from each of which the transaction simulator pays in turn, so that a later transaction of an
/// account is proven too, under the keys of its policy in force.
const MIN_PAYMENTS: u64 = 5;

fn params() -> ChainParams {
    ChainParams {
        chain_id: ChainId::from_static("DEV_44"),
        difficulty: TEST_DIFFICULTY,
        fee_params: DEFAULT_FEE_PARAMS,
        block_interval_secs: 10,
        difficulty_half_life_blocks: None,
        ..DEVNET_PARAMS
    }
}

/// A producer when `produce_blocks`, or else a node that does not mine or keep a pool.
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
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        finality: FINALITY,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: FORMAT,
        replace_proven_signatures: false,
        retention: Retention::full_archive(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// The transaction simulator, which dials `peers` and pays every [`PAYMENT_INTERVAL`].
fn tx_simulator_config(peers: Vec<SocketAddr>) -> TxSimulatorConfig {
    TxSimulatorConfig {
        node: config(peers, false),
        simulator: SimulatorConfig {
            num_accounts: 4,
            payment_interval: PAYMENT_INTERVAL,
            seed: 3,
            ..SimulatorConfig::default()
        },
    }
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

/// A block of the node's chain that holds transactions.
struct BlockWithTxs {
    block_hash: BlockHash,
    height: Height,
    num_txs: usize,
    /// The entries of its transactions' signatures, every one of which the proofs cover, in
    /// block order: the sender's one key, then, for a transfer its guardian co-signs, the
    /// guardian's.
    entries: Vec<TaggedAuthorizationEntry>,
}

impl BlockWithTxs {
    async fn assert_transaction_count(&self, handle: &NodeHandle) {
        let block = handle
            .block_contents(BlockSelector::Hash(self.block_hash), BlockParts::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            block.tx_list.len(),
            self.num_txs,
            "block at height {}",
            self.height.0
        );
    }
}

/// The blocks of the node's chain that hold transactions, in chain order.
async fn blocks_with_txs(handle: &NodeHandle) -> Vec<BlockWithTxs> {
    let chain_id = params().chain_id;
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
            let entries = transactions
                .iter()
                .flat_map(|transaction| {
                    let tx_hash = transaction.tx_hash(chain_id);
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
            blocks.push(BlockWithTxs {
                block_hash,
                height: Height(height),
                num_txs: transactions.len(),
                entries,
            });
        }
    }
    blocks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "Generating proofs takes minutes on a CI runner."]
async fn a_prover_proves_its_node_s_chain_into_one_chain_proof() {
    let producer = launch(&config(vec![], true)).await.unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let miner = LocalMiner::launch(&producer, reward_address(1))
        .await
        .unwrap();
    let tx_simulator = tx_simulator::launch(&tx_simulator_config(vec![producer_addr]))
        .await
        .unwrap();
    // The prover's node: it does not mine and keeps no pool.
    let node = launch(&config(vec![producer_addr], false)).await.unwrap();
    let handle = node.handle().clone();
    // A node like any other, connected to the prover's: it follows the chain by its
    // signatures, asks its peers for proven ranges, and replaces the signatures they cover.
    let node_addr = handle.local_addr().unwrap();
    let asking_node = launch(&DevnetConfig {
        replace_proven_signatures: true,
        // Signatures are replaced as soon as they are proven.
        retention: Retention::new(BlocksKept::Newest(0), BlocksKept::All, BlocksKept::All, 0)
            .unwrap(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
        ..config(vec![producer_addr, node_addr], false)
    })
    .await
    .unwrap();

    assert_eq!(handle.chain_proof().await.unwrap(), None);
    // Transactions in two blocks at least, so that the chain proof is a fold.
    wait_for("payments in two blocks on the prover's node", || async {
        let blocks = blocks_with_txs(&handle).await;
        // Exclude transfers that only bootstrap the simulator.
        let payments = tx_simulator.stats().confirmed;
        blocks.len() >= 2 && payments >= MIN_PAYMENTS
    })
    .await;
    tx_simulator.shutdown().await;
    // The transactions are fixed once the node holds every block the producer does and a
    // block is above the last one with transactions.
    wait_for("the chain's transactions to settle", || async {
        let head = handle.head().await.unwrap();
        let producer_head = producer.handle().head().await.unwrap();
        let pool_empty = producer.handle().pool_size().await.unwrap() == 0;
        let last_with_txs = blocks_with_txs(&handle)
            .await
            .last()
            .map(|block| block.block_hash);
        pool_empty && head.hash == producer_head.hash && last_with_txs != Some(head.hash)
    })
    .await;
    // Every block with a transaction closes a range, and the proven chain ends at the last of
    // them: the blocks after it hold none.
    let proven_blocks = blocks_with_txs(&handle).await;
    let last_proven_block = proven_blocks.last().expect("blocks with transactions");
    let (last_proven, last_proven_height) =
        (last_proven_block.block_hash, last_proven_block.height);
    // The simulator's accounts take the schemes in turn, so the proven chain holds entries of
    // every scheme: each is covered.
    for leaf in FORMAT.config().leaves {
        assert!(
            proven_blocks.iter().any(|block| block
                .entries
                .iter()
                .any(|entry| entry.scheme == leaf.scheme)),
            "no proven entry of {}",
            leaf.scheme.name()
        );
    }

    // The prover: a pool with one worker of the same format, and the loop on the node.
    let pool = WorkerPool::listen(SocketAddr::from(([127, 0, 0, 1], 0)), FORMAT.tag())
        .await
        .unwrap();
    // A false worker, the only worker until it has failed the first range and left.
    let false_worker = tokio::spawn(fail_one_range(pool.local_addr()));
    wait_for("the false worker to connect", || async {
        pool.num_workers() == 1
    })
    .await;
    let worker_config = WorkerConfig {
        prover: pool.local_addr().to_string(),
        format: FORMAT,
        redial_interval: Duration::from_millis(200),
    };
    let prover = tokio::spawn(
        ChainProver {
            chain_id: params().chain_id,
            handle: handle.clone(),
            pool,
            policy: RangePolicy {
                max_signatures: 1,
                max_blocks: 1,
                depth: 1,
            },
            format: FORMAT,
            max_ranges_in_flight: 4,
            reorg_depth: 2,
            poll_interval: Duration::from_millis(100),
            failure_backoff: Duration::from_secs(1),
        }
        .run(),
    );

    // The false worker is given the first range and fails it. Only then does a real worker
    // connect: the range is proven all the same, with every range after it.
    let failed_job = tokio::time::timeout(WAIT, false_worker)
        .await
        .expect("the false worker was given a range")
        .unwrap();
    assert_eq!(failed_job, JobId(0), "the first range the prover closed");
    let worker = tokio::spawn(async move { run_worker(&worker_config).await });

    wait_for(
        "the proven chain to reach the last block with a covered transaction",
        || async {
            assert!(!prover.is_finished(), "the prover loop stopped");
            assert!(!worker.is_finished(), "the proving worker stopped");
            handle.proven_head().await.unwrap().end == last_proven
        },
    )
    .await;

    // One range per block with a transaction, whatever lies between them, and one entry per key
    // that signed one: two for a transfer its guardian co-signs.
    assert_eq!(
        handle.proven_head().await.unwrap(),
        ProvenHead {
            end: last_proven,
            end_height: last_proven_height,
        }
    );
    // The chain proof is one proof for all of them: the stable verifier accepts it for the
    // ranges' digests folded in chain order, and for nothing else.
    let chain_proof = handle
        .chain_proof()
        .await
        .unwrap()
        .expect("a chain proof at the proven chain's end");
    assert_eq!(chain_proof.format, FORMAT.tag());
    assert_eq!(chain_proof.last, last_proven);
    assert_eq!(chain_proof.last_height, last_proven_height);
    let verifier = AuthorizationVerifier::of_format(FORMAT);
    let digests: Vec<Digest> = proven_blocks
        .iter()
        .map(|block| verifier.list_output(&block.entries).expect("entries"))
        .collect();
    let output = verifier.chain_output(&digests).expect("ranges");
    assert_eq!(chain_proof.output.0, output.0);
    assert_eq!(
        verifier.verify_output(chain_proof.proof.as_slice(), &output),
        Ok(())
    );
    let without_last = verifier
        .chain_output(&digests[..digests.len() - 1])
        .expect("at least two ranges");
    assert!(
        verifier
            .verify_output(chain_proof.proof.as_slice(), &without_last)
            .is_err()
    );

    // The other node asked the prover's node for its proven ranges, verified the listing
    // against its own blocks, and holds the same proven chain and chain proof.
    wait_for(
        "the asking node's proven chain to reach the same end",
        || async { asking_node.handle().proven_head().await.unwrap().end == last_proven },
    )
    .await;
    assert_eq!(
        asking_node.handle().proven_head().await.unwrap(),
        handle.proven_head().await.unwrap()
    );
    assert_eq!(
        asking_node.handle().chain_proof().await.unwrap(),
        Some(chain_proof.clone())
    );
    // On a tick after that, it holds the covered transactions without their signatures.
    wait_for(
        "the asking node to replace the proven signatures",
        || async {
            let mut replaced = true;
            for block in &proven_blocks {
                let transactions = asking_node
                    .handle()
                    .block_transactions(block.block_hash)
                    .await;
                replaced &= transactions.unwrap().is_none();
            }
            replaced
        },
    )
    .await;
    for block in &proven_blocks {
        block.assert_transaction_count(asking_node.handle()).await;
    }
    asking_node.shutdown().await;

    // A node that starts now, connected to the prover's node alone, syncs the proven chain
    // from its proof: it fetches the transactions without their signatures, executes them, and
    // commits them once the chain proof verifies. The blocks past the proven chain hold no
    // transaction.
    let late_node = launch(&config(vec![node_addr], false)).await.unwrap();
    wait_for(
        "the late node to reach the prover's node's head",
        || async {
            let head = handle.head().await.unwrap();
            late_node.handle().head().await.unwrap().height >= head.height
        },
    )
    .await;
    assert_eq!(
        late_node.handle().proven_head().await.unwrap().end,
        last_proven
    );
    assert_eq!(
        late_node.handle().chain_proof().await.unwrap(),
        Some(chain_proof.clone())
    );
    for block in &proven_blocks {
        // The block is there with its transactions, without their signatures.
        block.assert_transaction_count(late_node.handle()).await;
        assert_eq!(
            late_node
                .handle()
                .block_transactions(block.block_hash)
                .await
                .unwrap(),
            None,
            "the block at height {}",
            block.height.0
        );
    }
    // It verified no signature: the proofs cover every one.
    assert_eq!(
        late_node
            .handle()
            .metrics()
            .await
            .unwrap()
            .signatures_verified,
        0
    );
    let devnet_accounts = FundedAccounts::new(&params());
    let genesis = (0..devnet_accounts.len()).map(|index| devnet_accounts.address(index));
    let workers = (0..4).map(|index| params().worker_key(&SeedSource::Public, 0, index).address());
    for (index, address) in genesis.chain(workers).enumerate() {
        assert_eq!(
            late_node.handle().account(address).await.unwrap(),
            handle.account(address).await.unwrap(),
            "account {index}"
        );
    }
    late_node.shutdown().await;

    prover.abort();
    worker.abort();
    node.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}

/// A false worker of the test's format: it connects to the prover at `prover`, answers the
/// first range it is given with [`NotProvenReason::ProvingFailed`], and leaves. Returns the
/// number of that range.
async fn fail_one_range(prover: SocketAddr) -> JobId {
    let mut stream = TcpStream::connect(prover).await.unwrap();
    let hello = WorkerMessage::Hello {
        format: FORMAT.tag(),
    };
    write_message(&mut stream, &hello).await.unwrap();
    let ProverMessage::Prove { job, .. } = read_message(&mut stream, MAX_PROVER_MESSAGE_BYTES)
        .await
        .unwrap()
    else {
        panic!("the first job a prover gives is a range");
    };
    let not_proven = WorkerMessage::NotProven {
        job,
        reason: NotProvenReason::ProvingFailed,
    };
    write_message(&mut stream, &not_proven).await.unwrap();
    job
}
