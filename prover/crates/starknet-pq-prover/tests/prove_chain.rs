//! A prover proves the authorizations of a devnet's chain and its node keeps the result: the
//! ranges, the records and one chain proof, which the stable verifier accepts for the entries
//! of the chain's transactions.
//!
//! The network accepts the two schemes the proofs cover, SLH-DSA-SHA2-128s and SLH-BLAKE2s-128s,
//! and SLH-DSA-SHA2-128f, which they do not: its accounts take the three in turn. A producer and
//! a miner make blocks, and the transaction simulator sends a few payments from accounts of each
//! and is then stopped, so the transactions are fixed while the chain goes on with empty blocks.
//! The prover's node follows the chain, verifying signatures. A transaction with a signature of
//! SLH-DSA-SHA2-128f is not covered: its record says so, and the proofs hold no entry of it. The
//! prover proves under the insecure test format on one proving worker that connects to it over
//! localhost: one range per block with a covered transaction (N = 1), each block taken once one
//! block is above it (D = 1). Blocks without one close no range.
//!
//! A false worker connects first, says of the first range it is given that it cannot be
//! proven, and leaves: the prover gives that range to the workers again and loses nothing
//! else. Another node, connected to the prover's, follows the chain by its signatures, asks
//! the prover's node for its proven ranges, and ends with the same proven chain; set to replace
//! the signatures a proof covers, it then holds the covered transactions without them and
//! keeps the others whole. A node that starts once the chain is proven syncs it from the proof,
//! fetching the covered transactions without their signatures and the others whole, verifying
//! only theirs, and ends in the same state.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_authorization_proof::{AuthorizationEntry, TaggedAuthorizationEntry};
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FundedAccounts, SeedSource, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch};
use starknet_pq_devnet::local_miner::LocalMiner;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_ledger_core::Digest;
use starknet_pq_net::service::{BlockParts, BlockSelector, NodeHandle};
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::interval_size::IntervalSize;
use starknet_pq_p2p::node::{ProvenEndProof, ProvenHead};
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::{SignatureScheme, Transaction};
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_proof_verifier::{AuthorizationVerifier, ProofFormat};
use starknet_pq_prover::chain_prover::{ChainProver, PROVEN_SCHEMES, is_proven_scheme};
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
/// The scheme the network accepts beside [`PROVEN_SCHEMES`], which the proofs do not cover.
const UNPROVEN_SCHEME: SignatureScheme = SignatureScheme::SlhDsaSha2_128f;

fn params() -> ChainParams {
    ChainParams {
        chain_id: ChainId::from_static("DEV_44"),
        difficulty: TEST_DIFFICULTY,
        fee_params: DEFAULT_FEE_PARAMS,
        schemes: {
            let [first, second] = PROVEN_SCHEMES;
            SchemeSet::new(&[first, second, UNPROVEN_SCHEME]).expect("three distinct schemes")
        },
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
        params: params(),
        network: NetworkChoice::Devnet,
        relay_txs: produce_blocks,
        produce_blocks,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: None,
        storage_engine: Default::default(),
        metrics_listen: None,
        inbound_tx_wait_secs: 1,
        api_listen: None,
        mining_rpc: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        retention: Retention::unpruned(),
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
    /// The entries of its covered transactions' signatures, those of [`PROVEN_SCHEMES`] alone,
    /// in block order: the sender's one key, then, for a transfer its guardian co-signs, the
    /// guardian's.
    entries: Vec<TaggedAuthorizationEntry>,
    /// Its transactions with a signature of another scheme, which no proof covers.
    num_uncovered_txs: usize,
    /// The signatures those carry.
    num_uncovered_signatures: usize,
}

impl BlockWithTxs {
    /// Whether a proof covers one of its transactions: only such a block closes a range.
    fn has_covered_tx(&self) -> bool {
        self.num_txs > self.num_uncovered_txs
    }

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

/// Whether every signature `transaction` carries is of one of [`PROVEN_SCHEMES`].
fn is_covered(transaction: &Transaction) -> bool {
    transaction
        .authorization
        .entries()
        .all(|(_, signature)| is_proven_scheme(signature.scheme()))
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
            let (covered, uncovered): (Vec<&Transaction>, Vec<&Transaction>) = transactions
                .iter()
                .partition(|transaction| is_covered(transaction));
            let entries = covered
                .into_iter()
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
                num_uncovered_txs: uncovered.len(),
                num_uncovered_signatures: uncovered
                    .iter()
                    .map(|transaction| transaction.num_signatures())
                    .sum(),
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
    // The prover's node: it does not mine and keeps no pool, and has the format's verifier.
    let with_verifier = |peers: Vec<SocketAddr>| DevnetConfig {
        proof_format: Some(FORMAT),
        ..config(peers, false)
    };
    let node = launch(&with_verifier(vec![producer_addr])).await.unwrap();
    let handle = node.handle().clone();
    // A node like any other, connected to the prover's: it follows the chain by its
    // signatures, asks its peers for proven ranges, and replaces the signatures they cover.
    let node_addr = handle.local_addr().unwrap();
    let asking_node = launch(&DevnetConfig {
        replace_proven_signatures: true,
        checkpoint_cap: None,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
        ..with_verifier(vec![producer_addr, node_addr])
    })
    .await
    .unwrap();

    assert_eq!(handle.chain_proof().await.unwrap(), None);
    // Covered transactions in two blocks at least, so that the chain proof is a fold, and an
    // uncovered one before the last of them, so that the proven chain holds one.
    wait_for(
        "covered and uncovered payments in blocks on the prover's node",
        || async {
            let blocks = blocks_with_txs(&handle).await;
            // Exclude transfers that only bootstrap the simulator.
            let payments = tx_simulator.stats().confirmed;
            let covered_blocks = blocks.iter().filter(|block| block.has_covered_tx()).count();
            let uncovered_before_last_covered = blocks
                .iter()
                .rev()
                .skip_while(|block| !block.has_covered_tx())
                .any(|block| block.num_uncovered_txs > 0);
            covered_blocks >= 2 && uncovered_before_last_covered && payments >= MIN_PAYMENTS
        },
    )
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
    let all_blocks = blocks_with_txs(&handle).await;
    let num_uncovered_signatures: usize = all_blocks
        .iter()
        .map(|block| block.num_uncovered_signatures)
        .sum();
    // The proven chain ends at the last block with a covered transaction: the blocks after it
    // hold none, so they close no range.
    let last_proven_height = all_blocks
        .iter()
        .rev()
        .find(|block| block.has_covered_tx())
        .expect("blocks with covered transactions")
        .height;
    let in_proven_chain: Vec<&BlockWithTxs> = all_blocks
        .iter()
        .filter(|block| block.height <= last_proven_height)
        .collect();
    let proven_blocks: Vec<&BlockWithTxs> = in_proven_chain
        .iter()
        .copied()
        .filter(|block| block.has_covered_tx())
        .collect();
    let num_txs: usize = in_proven_chain.iter().map(|block| block.num_txs).sum();
    let num_entries: usize = proven_blocks.iter().map(|block| block.entries.len()).sum();
    // The simulator's accounts take the schemes in turn, so the proven chain holds entries of
    // both proven schemes: each is covered, not only the one the proofs covered before.
    for scheme in PROVEN_SCHEMES {
        assert!(
            proven_blocks
                .iter()
                .any(|block| block.entries.iter().any(|entry| entry.scheme == scheme)),
            "no proven entry of {}",
            scheme.name()
        );
    }
    let last_proven = proven_blocks
        .last()
        .expect("blocks with covered transactions")
        .block_hash;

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

    // One range per block with a covered transaction, whatever lies between them, one record
    // per transaction, covered or not, and one entry per key that signed a covered one: two for
    // a transfer its guardian co-signs.
    assert_eq!(
        handle.proven_head().await.unwrap(),
        ProvenHead {
            end: last_proven,
            end_height: last_proven_height,
            since_checkpoint: IntervalSize {
                num_ranges: u64::try_from(proven_blocks.len()).unwrap(),
                num_records: u64::try_from(num_txs).unwrap(),
                num_entries: u64::try_from(num_entries).unwrap(),
            },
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
    // A block whose transactions are all uncovered keeps every signature.
    for block in all_blocks.iter().filter(|block| !block.has_covered_tx()) {
        assert_eq!(
            asking_node
                .handle()
                .block_transactions(block.block_hash)
                .await
                .unwrap(),
            handle.block_transactions(block.block_hash).await.unwrap(),
            "the block at height {}",
            block.height.0
        );
    }
    for block in &all_blocks {
        block.assert_transaction_count(asking_node.handle()).await;
    }
    asking_node.shutdown().await;

    // A node that starts now, connected to the prover's node alone, syncs the proven chain
    // from its proof: it fetches the covered transactions without their signatures and the
    // others whole, verifying theirs, executes them, and commits them once the chain proof
    // verifies. The blocks past the proven chain it syncs by their signatures, which are all
    // uncovered.
    let late_node = launch(&with_verifier(vec![node_addr])).await.unwrap();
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
    for block in &all_blocks {
        // The block is there with its transactions. A block with a covered one holds that one
        // without its signatures; one whose transactions are all uncovered holds them whole.
        block.assert_transaction_count(late_node.handle()).await;
        let expected_transactions = if block.has_covered_tx() {
            None
        } else {
            handle.block_transactions(block.block_hash).await.unwrap()
        };
        assert_eq!(
            late_node
                .handle()
                .block_transactions(block.block_hash)
                .await
                .unwrap(),
            expected_transactions,
            "the block at height {}",
            block.height.0
        );
    }
    // The only signatures it verified are those no proof covers.
    assert!(num_uncovered_signatures > 0);
    assert_eq!(
        late_node
            .handle()
            .metrics()
            .await
            .unwrap()
            .signatures_verified,
        u64::try_from(num_uncovered_signatures).unwrap()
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

    // The node's proven chain is taken back to its last checkpoint, here genesis, as a
    // prover does that holds no chain proof where its node's proven chain ends. This prover
    // goes on from there, proves the ranges again, and ends with the same chain proof output.
    let rewound = handle
        .rewind_proven_chain_to_last_checkpoint()
        .await
        .unwrap();
    assert_eq!(rewound.end, genesis_hash(&handle).await);
    wait_for("the proven chain to reach the same end again", || async {
        assert!(!prover.is_finished(), "the prover loop stopped");
        assert!(!worker.is_finished(), "the proving worker stopped");
        handle.proven_head().await.unwrap().end == last_proven
    })
    .await;
    let ProvenEndProof::Held(again) = handle.proven_end_proof().await.unwrap() else {
        panic!("a chain proof at the proven chain's end");
    };
    assert_eq!(again.output, chain_proof.output);
    assert_eq!(
        verifier.verify_output(again.proof.as_slice(), &output),
        Ok(())
    );

    prover.abort();
    worker.abort();
    node.shutdown().await;
    miner.shutdown().await;
    producer.shutdown().await;
}

async fn genesis_hash(handle: &NodeHandle) -> BlockHash {
    handle
        .main_chain_at(Height(0))
        .await
        .unwrap()
        .expect("genesis")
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
