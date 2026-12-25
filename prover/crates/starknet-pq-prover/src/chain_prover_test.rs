//! The prover loop's choice of the chain proof to fold onto (design §8.6), against a node
//! whose proven chain is written straight into its storage: no block is mined and nothing is
//! proven, so these run with the fast tests. The rows name blocks the node does not hold,
//! which the paths under test never read.

use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_devnet::chain_params::{ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS};
use starknet_pq_net::service::{NodeHandle, ServiceConfig, start};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::interval_size::IntervalSize;
use starknet_pq_p2p::node::{Node, ProvenEndProof, ProvenHead};
use starknet_pq_p2p::proven_range::ProvenRange;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::storage::{MemoryStorage, Storage, WriteOp};
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_proof_verifier::ProofFormat;

use crate::chain_proof_window::HeldChainProof;
use crate::chain_prover::{ChainProver, OpenRange, PROVEN_SCHEMES, ProverStopped, Work};
use crate::range_policy::RangePolicy;
use crate::worker_pool::WorkerPool;

const FORMAT: ProofFormat = ProofFormat::InsecureTest;

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_46"),
    difficulty: 100_000,
    fee_params: DEFAULT_FEE_PARAMS,
    schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};

/// A block the node does not hold, told apart by `byte`.
fn block(byte: u8) -> BlockHash {
    BlockHash::from([byte; 32])
}

/// A chain proof of `format` that ends at the block `byte`, at `height`.
fn chain_proof(format: u8, byte: u8, height: u64) -> ChainProof {
    ChainProof {
        format,
        last: block(byte),
        last_height: Height(height),
        output: ProofOutput([byte; 32]),
        proof: ProofBytes::new(vec![byte; 16]).expect("under the cap"),
    }
}

/// A range from `after` to the block `byte` at `height`, with a digest.
fn range(after: BlockHash, byte: u8, height: u64) -> WriteOp {
    WriteOp::PutProvenRange {
        range: ProvenRange {
            after,
            last: block(byte),
            last_height: Height(height),
            num_entries: 1,
            digest: ProofOutput([byte; 32]),
        },
    }
}

/// The proof as the prover's window holds it.
fn held(chain_proof: &ChainProof) -> HeldChainProof {
    HeldChainProof {
        last: chain_proof.last,
        last_height: chain_proof.last_height,
        proof_bytes: chain_proof.proof.clone(),
        output: chain_proof.output.0,
    }
}

/// A prover on a node whose storage holds `rows(genesis)` of a proven chain, with no worker.
async fn prover_on(rows: impl FnOnce(BlockHash) -> Vec<WriteOp>) -> ChainProver {
    let genesis = PARAMS.genesis_header(Vec::new()).hash();
    let config = PARAMS.node_config(Vec::new(), false, None);
    // The node writes genesis at its first start; the proven chain's rows go in after it.
    let mut storage = Node::new(config.clone(), MemoryStorage::new(), PARAMS.rules(), 0)
        .unwrap()
        .into_storage();
    storage.write(rows(genesis));
    let node = Node::new(config, storage, PARAMS.rules(), 0).unwrap();
    let (handle, _service) = start(node, ServiceConfig::new(PARAMS.chain_id, None))
        .await
        .expect("a node with no listener starts");
    let pool = WorkerPool::listen(SocketAddr::from(([127, 0, 0, 1], 0)), FORMAT.tag())
        .await
        .expect("a free port");
    ChainProver {
        chain_id: PARAMS.chain_id,
        handle,
        pool,
        policy: RangePolicy::DEFAULT,
        format: FORMAT,
        max_ranges_in_flight: 1,
        reorg_depth: 100,
        poll_interval: Duration::from_millis(10),
        failure_backoff: Duration::from_millis(10),
    }
}

async fn proven_head(handle: &NodeHandle) -> ProvenHead {
    handle.proven_head().await.expect("the node runs")
}

#[tokio::test]
async fn test_at_genesis_there_is_no_proof_to_hold() {
    let prover = prover_on(|_| Vec::new()).await;
    let genesis = PARAMS.genesis_header(Vec::new()).hash();
    let mut work = Work::default();
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (genesis, Height::GENESIS))
            .await,
        Ok(true)
    );
    assert_eq!(work.chain_proofs.latest(), None);
}

#[tokio::test]
async fn test_a_proof_the_node_holds_at_its_proven_end_replaces_the_window() {
    let latest = chain_proof(FORMAT.tag(), 5, 5);
    let stored = latest.clone();
    let prover = prover_on(move |genesis| {
        vec![
            range(genesis, 5, 5),
            WriteOp::PutChainProof {
                chain_proof: stored,
            },
        ]
    })
    .await;
    let end = (block(5), Height(5));
    assert_eq!(proven_head(&prover.handle).await.end, end.0);

    // The window holds proofs of a chain that did not lead here: one below the end, and one
    // at the end's height on another block.
    let mut work = Work::default();
    work.chain_proofs
        .push(held(&chain_proof(FORMAT.tag(), 3, 3)));
    work.chain_proofs
        .push(held(&chain_proof(FORMAT.tag(), 9, 5)));
    assert_eq!(prover.holds_chain_proof_at(&mut work, end).await, Ok(true));
    // The node's proof is the window now, alone.
    assert_eq!(work.chain_proofs.heights().count(), 1);
    assert_eq!(work.chain_proofs.latest(), Some(&held(&latest)));
    // Asked again, the window answers: the node's proven chain is as it was.
    assert_eq!(prover.holds_chain_proof_at(&mut work, end).await, Ok(true));
    assert_eq!(work.chain_proofs.heights().count(), 1);
    assert_eq!(proven_head(&prover.handle).await.end, end.0);
}

#[tokio::test]
async fn test_a_proof_the_window_holds_at_the_proven_end_is_used_without_the_node_s() {
    // The node's proven chain ends at a range with no chain proof and no checkpoint at its
    // end, as after a reorg; the window holds the proof there, and one of a range above it.
    let prover = prover_on(|genesis| vec![range(genesis, 5, 5)]).await;
    let end = (block(5), Height(5));
    let kept = held(&chain_proof(FORMAT.tag(), 5, 5));
    let mut work = Work::default();
    work.chain_proofs.push(kept.clone());
    work.chain_proofs
        .push(held(&chain_proof(FORMAT.tag(), 7, 7)));
    assert_eq!(prover.holds_chain_proof_at(&mut work, end).await, Ok(true));
    // The proof above the end is dropped and the one at it is the latest; the node, which
    // has none there, was not sent back.
    assert_eq!(work.chain_proofs.heights().count(), 1);
    assert_eq!(work.chain_proofs.latest(), Some(&kept));
    assert_eq!(proven_head(&prover.handle).await.end, end.0);
}

#[tokio::test]
async fn test_a_proof_of_another_format_at_the_proven_end_stops_the_prover() {
    let prover = prover_on(|genesis| {
        vec![
            range(genesis, 5, 5),
            WriteOp::PutChainProof {
                chain_proof: chain_proof(0, 5, 5),
            },
        ]
    })
    .await;
    let mut work = Work::default();
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (block(5), Height(5)))
            .await,
        Err(ProverStopped::OtherFormat { found: 0 })
    );
    // Nothing was taken from it, and the node's proven chain is untouched.
    assert_eq!(work.chain_proofs.latest(), None);
    assert_eq!(proven_head(&prover.handle).await.end, block(5));
}

#[tokio::test]
async fn test_with_no_proof_at_the_proven_end_the_node_goes_back_to_its_last_checkpoint() {
    // A checkpoint at height 3 and a range past it to height 5, with no chain proof at its
    // end: what a reorg leaves, or a start after one.
    let checkpoint = chain_proof(FORMAT.tag(), 3, 3);
    let stored = checkpoint.clone();
    let prover = prover_on(move |genesis| {
        vec![
            range(genesis, 3, 3),
            WriteOp::PutCheckpoint {
                chain_proof: stored,
            },
            range(block(3), 5, 5),
        ]
    })
    .await;
    assert_eq!(
        proven_head(&prover.handle).await,
        ProvenHead {
            end: block(5),
            end_height: Height(5),
            since_checkpoint: IntervalSize {
                num_ranges: 1,
                num_records: 0,
                num_entries: 1,
            },
        }
    );

    // The window holds a proof below the end, which is no use there.
    let mut work = Work::default();
    work.chain_proofs
        .push(held(&chain_proof(FORMAT.tag(), 2, 2)));
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (block(5), Height(5)))
            .await,
        Ok(false)
    );
    // The node's proven chain ends at its checkpoint now.
    assert_eq!(
        proven_head(&prover.handle).await,
        ProvenHead {
            end: block(3),
            end_height: Height(3),
            since_checkpoint: IntervalSize::EMPTY,
        }
    );
    // At the next look the prover reads the checkpoint's proof, and folds on from it.
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (block(3), Height(3)))
            .await,
        Ok(true)
    );
    assert_eq!(work.chain_proofs.heights().count(), 1);
    assert_eq!(work.chain_proofs.latest(), Some(&held(&checkpoint)));
}

#[tokio::test]
async fn test_under_a_proof_ahead_the_prover_gives_up_its_ranges_and_waits_without_going_back() {
    // The rows of the test above, which a node that took the range to height 5 under a proof
    // that ends past it holds as well: no chain proof at the end of its proven chain.
    let prover = prover_on(|genesis| {
        vec![
            range(genesis, 3, 3),
            WriteOp::PutCheckpoint {
                chain_proof: chain_proof(FORMAT.tag(), 3, 3),
            },
            range(block(3), 5, 5),
        ]
    })
    .await;
    let end = (block(5), Height(5));
    let mut work = Work {
        open: Some(OpenRange::starting_after(end)),
        ..Work::default()
    };

    assert_eq!(
        prover
            .resume_from_end_proof(&mut work, end, ProvenEndProof::Ahead)
            .await,
        Ok(false)
    );
    assert!(work.open.is_none());
    assert!(work.waits_for_proof_ahead);
    assert_eq!(work.chain_proofs.latest(), None);
    // The range past the checkpoint stays: the node's peers prove it, not this prover.
    assert_eq!(
        proven_head(&prover.handle).await,
        ProvenHead {
            end: block(5),
            end_height: Height(5),
            since_checkpoint: IntervalSize {
                num_ranges: 1,
                num_records: 0,
                num_entries: 1,
            },
        }
    );

    // Once the node's proven chain ends at that proof the prover folds on from it.
    let proof_at_end = chain_proof(FORMAT.tag(), 5, 5);
    assert_eq!(
        prover
            .resume_from_end_proof(&mut work, end, ProvenEndProof::Held(proof_at_end.clone()))
            .await,
        Ok(true)
    );
    assert!(!work.waits_for_proof_ahead);
    assert_eq!(work.chain_proofs.latest(), Some(&held(&proof_at_end)));
}

#[tokio::test]
async fn test_with_no_proof_and_no_checkpoint_the_node_goes_back_to_genesis() {
    let prover = prover_on(|genesis| vec![range(genesis, 5, 5)]).await;
    let genesis = PARAMS.genesis_header(Vec::new()).hash();
    let mut work = Work::default();
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (block(5), Height(5)))
            .await,
        Ok(false)
    );
    assert_eq!(
        proven_head(&prover.handle).await,
        ProvenHead {
            end: genesis,
            end_height: Height::GENESIS,
            since_checkpoint: IntervalSize::EMPTY,
        }
    );
    assert_eq!(
        prover
            .holds_chain_proof_at(&mut work, (genesis, Height::GENESIS))
            .await,
        Ok(true)
    );
    assert_eq!(work.chain_proofs.latest(), None);
}

#[test]
fn test_the_proven_schemes_are_those_of_every_format_s_leaves() {
    // What the prover admits is what every format proves a leaf of, in the leaves' order.
    for format in ProofFormat::ALL {
        let leaf_schemes: Vec<SignatureScheme> = format
            .config()
            .leaves
            .iter()
            .map(|leaf| leaf.scheme)
            .collect();
        assert_eq!(leaf_schemes, PROVEN_SCHEMES, "{format:?}");
    }
}
