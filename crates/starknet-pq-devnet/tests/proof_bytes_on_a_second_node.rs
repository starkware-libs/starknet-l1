//! What a pool hands in and what the network keeps: a proof of work goes to a producer's
//! mining port in the bytes pool software sends, and the producer and a second node, which
//! is sent the block as a peer, both store it in the one encoding of its AuxPoW. A proof that
//! is handed in with another parent block hash and with the coinbase's witness is stored as
//! that encoding; a proof that is handed in as that encoding is stored byte for byte.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use redb::{Database, ReadableDatabase as _, TableDefinition};
use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_api::mining_credential::MiningAuth;
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_ledger_core::{DecodeError, Encode as _, decode_exact};
use starknet_pq_miner::aux_block::AuxBlock;
use starknet_pq_miner::aux_rpc_client::AuxRpcClient;
use starknet_pq_miner::hashing_thread::{AuxWork, ExtraNonceRun, HashingThread, StepOutcome};
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::{ChainId, Height};
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};
use starknet_pq_storage::storage_engine::StorageEngine;
use tempfile::TempDir;
use tokio::net::TcpListener;

const WAIT: Duration = Duration::from_secs(60);

/// A node that keeps its chain in `data_dir`: a producer when `produce_blocks`, with no
/// miner but the test.
fn config(peers: Vec<SocketAddr>, produce_blocks: bool, data_dir: &Path) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_53"),
            // 16 hashes a block, so the test finds a proof in one batch.
            difficulty: 16,
            fee_params: DEFAULT_FEE_PARAMS,
            schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks,
        status_interval: Duration::from_secs(1),
        run_for: None,
        data_dir: Some(data_dir.to_path_buf()),
        storage_engine: StorageEngine::Redb,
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

/// Polls `check` until it returns `true`, failing after [`WAIT`].
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let started = Instant::now();
    while !check().await {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An AuxPoW for `aux_block`, found as the miner's hashing thread finds one.
fn aux_pow_for(aux_block: &AuxBlock) -> AuxPow {
    let work = AuxWork {
        block_hash: aux_block.block_hash,
        target: aux_block.bits,
    };
    let extra_nonces = ExtraNonceRun::split(1, 1.try_into().unwrap())[0];
    let mut hashing_thread = HashingThread::new(work, extra_nonces, 4_096.try_into().unwrap());
    // At 16 hashes a block a batch of 4,096 misses once in 2^381.
    match hashing_thread.step().outcome {
        StepOutcome::Found(aux_pow) => aux_pow,
        outcome => panic!("no AuxPoW in the first batch: {outcome:?}"),
    }
}

/// `aux_pow` as a pool may hand it in, in two ways that are not its encoding: the coinbase
/// serialized with a witness of one item (BIP 144), and zeros for the parent block hash,
/// as Namecoin Core itself writes the field.
fn handed_in_with_a_witness_and_a_zero_hash(aux_pow: &AuxPow) -> Vec<u8> {
    let encoded = aux_pow.encode();
    let coinbase_tx = aux_pow.coinbase_tx.as_slice();
    let (version, rest) = coinbase_tx.split_at(4);
    let (inputs_and_outputs, lock_time) = rest.split_at(rest.len() - 4);
    let mut handed_in = version.to_vec();
    // The marker and the flag, and before the lock time one item of 32 bytes.
    handed_in.extend_from_slice(&[0x00, 0x01]);
    handed_in.extend_from_slice(inputs_and_outputs);
    handed_in.extend_from_slice(&[1, 32]);
    handed_in.extend_from_slice(&[0xee; 32]);
    handed_in.extend_from_slice(lock_time);
    handed_in.extend_from_slice(&[0; 32]);
    handed_in.extend_from_slice(&encoded[coinbase_tx.len() + 32..]);
    handed_in
}

/// Waits until `node` stores an AuxPoW of `block_hash`, and returns its encoding.
async fn stored_aux_pow_bytes(node: &DevnetProducer, block_hash: BlockHash, what: &str) -> Vec<u8> {
    wait_for(what, || async {
        node.handle().aux_pow(block_hash).await.unwrap().is_some()
    })
    .await;
    node.handle()
        .aux_pow(block_hash)
        .await
        .unwrap()
        .expect("the AuxPoW was just seen")
        .encode()
}

/// The row of the AuxPoW of `block_hash` in the database file of `data_dir`, which no process
/// holds open: the bytes as they are stored, read past the storage crate's decoder. The
/// table is the storage crate's, by its name and key.
fn aux_pow_row_on_disk(data_dir: &Path, block_hash: BlockHash) -> Vec<u8> {
    const AUX_POWS: TableDefinition<'_, &[u8], &[u8]> = TableDefinition::new("aux_pows");
    let database = Database::open(data_dir.join(StorageEngine::Redb.database_name()))
        .expect("the database opens once its node stopped");
    let read = database.begin_read().unwrap();
    let aux_pows = read.open_table(AUX_POWS).unwrap();
    aux_pows
        .get(block_hash.as_bytes().as_slice())
        .unwrap()
        .expect("the block's AuxPoW is on disk")
        .value()
        .to_vec()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_node_stores_the_one_encoding_of_a_proof_whatever_was_handed_in() {
    let producer_dir = TempDir::new().unwrap();
    let second_dir = TempDir::new().unwrap();
    let producer = launch(&config(vec![], true, producer_dir.path()))
        .await
        .unwrap();
    let producer_addr = producer.handle().local_addr().unwrap();
    let second = launch(&config(vec![producer_addr], false, second_dir.path()))
        .await
        .unwrap();
    wait_for("the two nodes connected", || async {
        producer.handle().num_peers().await.unwrap() == 1
            && second.handle().num_peers().await.unwrap() == 1
    })
    .await;

    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let mining_server = producer
        .serve_mining(
            listener,
            MiningAuth::Off,
            TargetName::default(),
            Arc::default(),
        )
        .unwrap();
    let endpoint =
        JsonRpcEndpoint::from_url(&format!("http://{}/", mining_server.local_addr())).unwrap();
    let client = AuxRpcClient::new(endpoint, None);
    let pool_address = reward_address(7);

    // Block 1: a proof handed in with a witness and a zero parent block hash.
    let first = client.create_aux_block(&pool_address).await.unwrap();
    assert_eq!(first.aux_pow_chain_id, AUX_POW_CHAIN_ID);
    let first_aux_pow = aux_pow_for(&first);
    let first_canonical = first_aux_pow.encode();
    let first_handed_in = handed_in_with_a_witness_and_a_zero_hash(&first_aux_pow);
    assert_eq!(first_handed_in.len(), first_canonical.len() + 2 + 34);
    // What is handed in is no encoding of an AuxPoW: a node would refuse it from a peer.
    assert_eq!(
        decode_exact::<AuxPow>(&first_handed_in),
        Err(DecodeError::Invalid {
            type_name: "AuxPow",
            reason: "the coinbase transaction is serialized with a witness",
        })
    );
    assert_eq!(
        client
            .submit_aux_block(&first.block_hash, &first_handed_in)
            .await,
        Ok(true)
    );
    assert_eq!(
        stored_aux_pow_bytes(&producer, first.block_hash, "the producer to store block 1").await,
        first_canonical
    );
    assert_eq!(
        stored_aux_pow_bytes(
            &second,
            first.block_hash,
            "the second node to store block 1"
        )
        .await,
        first_canonical
    );

    // Block 2: a proof handed in as the encoding of its AuxPoW.
    let next = client.create_aux_block(&pool_address).await.unwrap();
    assert_eq!(next.previous_block_hash, first.block_hash);
    let next_canonical = aux_pow_for(&next).encode();
    assert_eq!(
        client
            .submit_aux_block(&next.block_hash, &next_canonical)
            .await,
        Ok(true)
    );
    assert_eq!(
        stored_aux_pow_bytes(&producer, next.block_hash, "the producer to store block 2").await,
        next_canonical
    );
    assert_eq!(
        stored_aux_pow_bytes(&second, next.block_hash, "the second node to store block 2").await,
        next_canonical
    );
    wait_for("the second node on the producer's head", || async {
        let head = second.handle().head().await.unwrap();
        head.hash == next.block_hash && head.height == Height(2)
    })
    .await;

    // Once the nodes stopped, the rows of their database files hold the same bytes.
    mining_server.stop().await;
    second.shutdown().await;
    producer.shutdown().await;
    for data_dir in [producer_dir.path(), second_dir.path()] {
        assert_eq!(
            aux_pow_row_on_disk(data_dir, first.block_hash),
            first_canonical
        );
        assert_eq!(
            aux_pow_row_on_disk(data_dir, next.block_hash),
            next_canonical
        );
    }
}
