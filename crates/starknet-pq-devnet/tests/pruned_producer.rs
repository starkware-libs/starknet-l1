//! A producer on disk that keeps its newest blocks alone prunes the rest while it produces:
//! its figures say exactly which blocks and transactions went, a pruned block's transactions
//! are gone while its header is served, a transaction's status says from which height the
//! producer still has transactions, the newest blocks read whole, and its API says of a
//! pruned block that it is pruned (`BLOCK_PRUNED`), which is no failure of the node. It keeps
//! producing, and a second run on the same data directory keeps the head and prunes the blocks
//! that come after it, from where the first run got. A second node, which prunes nothing,
//! follows the producer's head throughout and still serves what the producer deleted.
//!
//! The test is the producer's only miner, so every block is one it mined and every count is
//! fixed.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use starknet_pq_api::api_server::ApiServer;
use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_api::mining_credential::MiningAuth;
use starknet_pq_api::mining_server::MiningServer;
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FundedAccounts, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, DevnetProducer, launch};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_ledger_core::{Encode as _, RoleLists, TokenId, TransactionVersion, TripletIndex};
use starknet_pq_miner::aux_rpc_client::AuxRpcClient;
use starknet_pq_miner::hashing_thread::{AuxWork, ExtraNonceRun, HashingThread, StepOutcome};
use starknet_pq_net::service::{BlockParts, BlockReadError, BlockSelector, TxStatus};
use starknet_pq_p2p::hash::{BlockHash, TxHash};
use starknet_pq_p2p::node::{SubmitOutcome, TxInclusion};
use starknet_pq_p2p::pruning::{PruneBatchTxs, PruneMetrics};
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::storage::ChainHead;
use starknet_pq_p2p::transaction::{
    Action, Amount, Nonce, Transaction, Transfer, Transfers, TxBody,
};
use starknet_pq_p2p::units::{ChainId, Height};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WAIT: Duration = Duration::from_secs(60);

/// The number of newest blocks the producer keeps, and the depth that stands in for finality.
const DEPTH: u64 = 4;
/// The height the first run mines to after its payments: three times the depth.
const FIRST_RUN_HEIGHT: Height = Height(12);
/// The blocks the second run adds: more than the depth, so that it prunes blocks of its own.
const SECOND_RUN_BLOCKS: u64 = 6;
/// The blocks mined at most before a pooled payment is in one: the template of the block
/// after the next lists it.
const MAX_BLOCKS_TO_INCLUDE: usize = 4;

const PARAMS: ChainParams = ChainParams {
    chain_id: ChainId::from_static("DEV_61"),
    // 16 hashes a block, so the test finds a proof in one batch.
    difficulty: 16,
    fee_params: DEFAULT_FEE_PARAMS,
    block_interval_secs: 10,
    difficulty_half_life_blocks: None,
    ..DEVNET_PARAMS
};
/// The funded account the test pays from: its transfers wait for nothing.
const PAYER: usize = 0;

/// A node of the test network that keeps everything, in memory.
fn config(peers: Vec<SocketAddr>) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params: PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: false,
        data_dir: None,
        metrics_listen: None,
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        max_pool_bytes: 1 << 28,
        pool_tx_ttl_secs: 3_600,
        inbound_tx_wait_secs: 1,
        discovery: Default::default(),
        log_connections: false,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// A producer on a database in `data_dir` that keeps its newest [`DEPTH`] blocks, and prunes a full
/// block's transactions a batch: blocks ten seconds apart add more each second than the default
/// batch takes, and every batch of the test is far under either.
fn pruning_producer_config(data_dir: &Path, peers: Vec<SocketAddr>) -> DevnetConfig {
    let prune_batch_txs = PruneBatchTxs::new(
        PARAMS.max_txs_per_block,
        PARAMS.max_txs_per_block,
        PARAMS.block_interval_secs,
    )
    .unwrap();
    DevnetConfig {
        produce_blocks: true,
        data_dir: Some(data_dir.to_path_buf()),
        retention: Retention::pruned(DEPTH),
        prune_batch_txs,
        ..config(peers)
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The answer of `api`, a node's JSON-RPC API, to `spq_getBlock` for the current chain's
/// block at `height` with its transactions' bodies: the whole response object.
async fn get_block(api: SocketAddr, height: Height) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "spq_getBlock",
        "params": {"block_id": height.0.to_string(), "bodies": true},
    })
    .to_string();
    let mut stream = TcpStream::connect(api).await.unwrap();
    let head = format!(
        "POST /v0 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        request.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let (head, body) = answer
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no HTTP answer: {answer}"));
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    serde_json::from_str(body).unwrap_or_else(|_| panic!("not JSON: {body}"))
}

/// The ports of a producer that the test calls: its mining calls, with the test as their one
/// caller, so that a block joins the chain only when the test mines it; and its API.
struct ProducerPorts {
    mining_server: MiningServer,
    client: AuxRpcClient,
    api_server: ApiServer,
}

impl ProducerPorts {
    async fn of(producer: &DevnetProducer) -> Self {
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
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        Self {
            mining_server,
            client: AuxRpcClient::new(endpoint, None),
            api_server: producer.serve_api(&PARAMS, listener).unwrap(),
        }
    }

    /// Where the producer's API is served.
    fn api(&self) -> SocketAddr {
        self.api_server.local_addr()
    }

    /// Mines one block on `producer`'s head, which is the head when this returns.
    async fn mine_block(&self, producer: &DevnetProducer) -> ChainHead {
        let aux_block = self
            .client
            .create_aux_block(&reward_address(1))
            .await
            .unwrap();
        let work = AuxWork {
            block_hash: aux_block.block_hash,
            target: aux_block.bits,
        };
        let extra_nonces = ExtraNonceRun::split(1, 1.try_into().unwrap())[0];
        let mut hashing_thread = HashingThread::new(work, extra_nonces, 4_096.try_into().unwrap());
        // At 16 hashes a block a batch of 4,096 misses once in 2^381.
        let aux_pow = match hashing_thread.step().outcome {
            StepOutcome::Found(aux_pow) => aux_pow,
            outcome => panic!("no AuxPoW in the first batch: {outcome:?}"),
        };
        assert_eq!(
            self.client
                .submit_aux_block(&aux_block.block_hash, &aux_pow.encode())
                .await,
            Ok(true)
        );
        let head = producer.handle().head().await.unwrap();
        assert_eq!(
            head.hash, aux_block.block_hash,
            "the mined block is the head"
        );
        head
    }

    async fn stop(self) {
        self.mining_server.stop().await;
        self.api_server.stop().await;
    }
}

/// The chain the test mined: the head it had at each height, genesis first, and the payments
/// with the height of the block that holds each.
struct MinedChain {
    heads: Vec<ChainHead>,
    payments: Vec<(TxHash, Height)>,
}

impl MinedChain {
    async fn from_genesis(producer: &DevnetProducer) -> Self {
        let genesis = producer.handle().head().await.unwrap();
        assert_eq!(genesis.height, Height::GENESIS);
        Self {
            heads: vec![genesis],
            payments: Vec::new(),
        }
    }

    fn head(&self) -> ChainHead {
        *self.heads.last().unwrap()
    }

    fn hash_at(&self, height: Height) -> BlockHash {
        self.heads[usize::try_from(height.0).unwrap()].hash
    }

    /// The payments in the block at `height`, in the order the test made them: one account
    /// pays, so a block holds one at most.
    fn payments_at(&self, height: Height) -> Vec<TxHash> {
        self.payments
            .iter()
            .filter(|(_, included_at)| *included_at == height)
            .map(|(tx_hash, _)| *tx_hash)
            .collect()
    }

    /// The payments in the blocks above `floor` and up to `ceiling`.
    fn num_payments_in(&self, floor: Height, ceiling: Height) -> u64 {
        let num_payments = self
            .payments
            .iter()
            .filter(|(_, included_at)| floor < *included_at && *included_at <= ceiling)
            .count();
        u64::try_from(num_payments).unwrap()
    }

    /// Mines one block on `producer`.
    async fn mine_block(&mut self, ports: &ProducerPorts, producer: &DevnetProducer) {
        let head = ports.mine_block(producer).await;
        assert_eq!(head.height.0, self.head().height.0 + 1);
        self.heads.push(head);
    }

    /// Mines on `producer` up to `height`.
    async fn mine_to(&mut self, ports: &ProducerPorts, producer: &DevnetProducer, height: Height) {
        while self.head().height < height {
            self.mine_block(ports, producer).await;
        }
    }

    /// Hands `producer` the payer's payment at `nonce` and mines until a block holds it.
    async fn mine_payment(
        &mut self,
        ports: &ProducerPorts,
        producer: &DevnetProducer,
        payer: &FundedAccounts,
        nonce: u64,
    ) {
        let transaction = payment(payer, nonce);
        let tx_hash = transaction.tx_hash(PARAMS.chain_id);
        assert_eq!(
            producer
                .handle()
                .submit_transaction(transaction)
                .await
                .unwrap(),
            SubmitOutcome::Pool
        );
        for _ in 0..MAX_BLOCKS_TO_INCLUDE {
            self.mine_block(ports, producer).await;
            let status = producer.handle().tx_status(tx_hash).await.unwrap();
            if let Some(TxInclusion { height, .. }) = status.inclusion {
                assert_eq!(height, self.head().height, "the newest block holds it");
                self.payments.push((tx_hash, height));
                return;
            }
        }
        panic!("the payment at nonce {nonce} is in none of {MAX_BLOCKS_TO_INCLUDE} blocks");
    }
}

/// A payment of the payer at `nonce`, signed with its key.
fn payment(payer: &FundedAccounts, nonce: u64) -> Transaction {
    let body = TxBody {
        version: TransactionVersion::V1,
        sender: payer.address(PAYER),
        nonce: Nonce(nonce),
        price: DEFAULT_FEE_PARAMS.min_price(),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            token_id: TokenId::Strk,
            transfers: Transfers::new(vec![Transfer {
                recipient: reward_address(9),
                amount: Amount(1_000),
            }])
            .unwrap(),
        },
        metadata: None,
    };
    let owner = payer
        .key(PAYER)
        .authorize_tx(&body.tx_hash(PARAMS.chain_id));
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(Some(owner), None),
    }
}

/// Waits until `producer`, whose run started on a chain pruned up to `pruned_at_start`, has
/// pruned every block of `chain` below the newest [`DEPTH`] and nothing else, and has none
/// left to prune. Returns the height of the last block pruned.
async fn wait_until_pruned(
    producer: &DevnetProducer,
    chain: &MinedChain,
    pruned_at_start: Height,
) -> Height {
    let last_pruned = Height(chain.head().height.0 - DEPTH);
    let expected = (
        last_pruned.0 - pruned_at_start.0,
        chain.num_payments_in(pruned_at_start, last_pruned),
        0,
    );
    let started = Instant::now();
    loop {
        let PruneMetrics {
            num_batches,
            num_blocks,
            num_txs,
            lag_blocks,
            batch_durations,
        } = producer.metrics_snapshot().await.unwrap().node.prune;
        if (num_blocks, num_txs, lag_blocks) == expected {
            assert_eq!(batch_durations.count(), num_batches);
            return last_pruned;
        }
        assert!(
            started.elapsed() < WAIT,
            "the producer pruned (blocks, transactions, lag) = \
             {:?} under a head at {}, and {expected:?} was expected",
            (num_blocks, num_txs, lag_blocks),
            chain.head().height.0,
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Checks what `producer` serves of `chain` once it pruned up to `last_pruned`, from its
/// handle and from its API at `api`: every header, no transaction of a pruned block, and
/// every newer block whole.
async fn assert_serves_the_newest_blocks_alone(
    producer: &DevnetProducer,
    api: SocketAddr,
    chain: &MinedChain,
    last_pruned: Height,
) {
    let handle = producer.handle();
    assert_eq!(handle.head().await.unwrap(), chain.head());
    let status_of = |inclusion| TxStatus {
        head: chain.head(),
        txs_kept_from_height: last_pruned.plus(1),
        inclusion,
        delayed: Ok(None),
    };
    for height in (1..=chain.head().height.0).map(Height) {
        let block_hash = chain.hash_at(height);
        assert_eq!(
            handle.main_chain_at(height).await.unwrap(),
            Some(block_hash)
        );
        let stored = handle.header(block_hash).await.unwrap();
        assert_eq!(
            stored.map(|stored| stored.height),
            Some(height),
            "the header at {height:?} is served"
        );
        let payments = chain.payments_at(height);
        let transactions = handle.block_transactions(block_hash).await.unwrap();
        let listed = transactions.map(|transactions| {
            transactions
                .iter()
                .map(|transaction| transaction.tx_hash(PARAMS.chain_id))
                .collect::<Vec<_>>()
        });
        let api_answer = get_block(api, height).await;
        if height <= last_pruned {
            assert_eq!(listed, None, "the block at {height:?} is pruned");
            assert_eq!(
                handle
                    .block_contents(BlockSelector::Height(height), BlockParts::default())
                    .await,
                Err(BlockReadError::PrunedTxList(block_hash))
            );
            assert_eq!(
                api_answer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": {"code": 37, "message": "BLOCK_PRUNED"},
                }),
                "the API's answer for the pruned block at {height:?}"
            );
            for tx_hash in payments {
                assert_eq!(
                    handle.tx_status(tx_hash).await.unwrap(),
                    status_of(None),
                    "pruned at {height:?}"
                );
                assert!(!handle.has_tx(tx_hash).await.unwrap());
            }
        } else {
            assert_eq!(listed, Some(payments.clone()), "the block at {height:?}");
            let contents = handle
                .block_contents(
                    BlockSelector::Height(height),
                    BlockParts {
                        bodies: true,
                        raw: false,
                        releases: true,
                    },
                )
                .await
                .unwrap()
                .expect("a block of the current chain");
            assert_eq!(contents.hash, block_hash);
            let bodies = contents.bodies.expect("the bodies were asked for");
            assert_eq!(
                bodies
                    .iter()
                    .map(|body| body.as_ref().map(|body| body.body.tx_hash(PARAMS.chain_id)))
                    .collect::<Vec<_>>(),
                payments.iter().copied().map(Some).collect::<Vec<_>>(),
                "the bodies of the block at {height:?}"
            );
            assert!(contents.releases.is_some());
            let tx_entries = api_answer["result"]["tx_entries"]
                .as_array()
                .unwrap_or_else(|| panic!("the API's answer at {height:?}: {api_answer}"));
            assert_eq!(tx_entries.len(), payments.len());
            assert_eq!(
                api_answer["result"]["hash"],
                json!(format!("0x{block_hash}"))
            );
            for (position, tx_hash) in (0u32..).zip(payments) {
                assert_eq!(
                    handle.tx_status(tx_hash).await.unwrap(),
                    status_of(Some(TxInclusion {
                        block_hash,
                        height,
                        position
                    }))
                );
            }
        }
    }
}

/// Waits until `follower`, which prunes nothing, is on `chain`'s head, and checks that it
/// holds the transactions of every block, those `producer` deleted included, says so of each
/// payment's status, and has the payer's account as the producer has it.
async fn assert_follows_and_keeps_everything(
    follower: &DevnetProducer,
    producer: &DevnetProducer,
    chain: &MinedChain,
    payer: &FundedAccounts,
) {
    wait_for("the second node on the producer's head", || async {
        follower.handle().head().await.unwrap() == chain.head()
    })
    .await;
    for height in (1..=chain.head().height.0).map(Height) {
        let transactions = follower
            .handle()
            .block_transactions(chain.hash_at(height))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("the second node holds the block at {height:?} whole"));
        assert_eq!(
            transactions
                .iter()
                .map(|transaction| transaction.tx_hash(PARAMS.chain_id))
                .collect::<Vec<_>>(),
            chain.payments_at(height)
        );
        for (position, tx_hash) in (0u32..).zip(chain.payments_at(height)) {
            assert_eq!(
                follower.handle().tx_status(tx_hash).await.unwrap(),
                TxStatus {
                    head: chain.head(),
                    txs_kept_from_height: Height(1),
                    inclusion: Some(TxInclusion {
                        block_hash: chain.hash_at(height),
                        height,
                        position,
                    }),
                    delayed: Ok(None),
                }
            );
        }
    }
    let address = payer.address(PAYER);
    let record = producer.handle().account(address).await.unwrap();
    assert_eq!(
        *record.nonce,
        u64::try_from(chain.payments.len()).unwrap(),
        "every payment is in the producer's state"
    );
    assert_eq!(follower.handle().account(address).await.unwrap(), record);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_prunes_while_it_produces_and_after_a_restart() {
    let payer = FundedAccounts::derive(&PARAMS, PAYER + 1, None);
    let data_dir = TempDir::new().unwrap();

    // First run: payments in the first blocks, then blocks up to three times the depth.
    let producer = launch(&pruning_producer_config(data_dir.path(), vec![]))
        .await
        .unwrap();
    let follower = launch(&config(vec![producer.handle().local_addr().unwrap()]))
        .await
        .unwrap();
    wait_for("the two nodes connected", || async {
        producer.handle().num_peers().await.unwrap() == 1
            && follower.handle().num_peers().await.unwrap() == 1
    })
    .await;
    let ports = ProducerPorts::of(&producer).await;
    let mut chain = MinedChain::from_genesis(&producer).await;
    for nonce in 0..3 {
        chain.mine_payment(&ports, &producer, &payer, nonce).await;
    }
    chain.mine_to(&ports, &producer, FIRST_RUN_HEIGHT).await;
    let last_pruned = wait_until_pruned(&producer, &chain, Height::GENESIS).await;
    assert_eq!(last_pruned, Height(FIRST_RUN_HEIGHT.0 - DEPTH));
    assert_eq!(
        chain.num_payments_in(Height::GENESIS, last_pruned),
        3,
        "the fixture: every payment so far is in a block that is pruned"
    );
    assert_serves_the_newest_blocks_alone(&producer, ports.api(), &chain, last_pruned).await;
    assert_follows_and_keeps_everything(&follower, &producer, &chain, &payer).await;

    // It keeps producing: a payment after the pruning is included, and the blocks that pass
    // the depth with it are pruned in their turn.
    chain.mine_payment(&ports, &producer, &payer, 3).await;
    let last_pruned = wait_until_pruned(&producer, &chain, Height::GENESIS).await;
    assert_serves_the_newest_blocks_alone(&producer, ports.api(), &chain, last_pruned).await;
    assert_follows_and_keeps_everything(&follower, &producer, &chain, &payer).await;

    // The writes of the database that connect a block are timed, and so is each block the
    // node connects.
    let snapshot = producer.metrics_snapshot().await.unwrap();
    let num_blocks_connected = chain.head().height.0;
    let storage_connect_writes = snapshot
        .storage_connect_writes
        .expect("a producer on disk times its writes");
    // The write that stored genesis made it the head, as the write of each block after it.
    assert_eq!(storage_connect_writes.count(), num_blocks_connected + 1);
    assert_eq!(
        snapshot.node.block_connect_durations.count(),
        num_blocks_connected
    );
    let follower_addr = follower.handle().local_addr().unwrap();
    ports.stop().await;
    producer.shutdown().await;

    // Second run, on the same data directory: the head is the stored one, what was pruned
    // stays pruned, and nothing is pruned twice.
    let producer = launch(&pruning_producer_config(
        data_dir.path(),
        vec![follower_addr],
    ))
    .await
    .unwrap();
    assert_eq!(producer.handle().head().await.unwrap(), chain.head());
    let ports = ProducerPorts::of(&producer).await;
    assert_eq!(
        wait_until_pruned(&producer, &chain, last_pruned).await,
        last_pruned
    );
    assert_serves_the_newest_blocks_alone(&producer, ports.api(), &chain, last_pruned).await;
    wait_for("the two nodes connected again", || async {
        producer.handle().num_peers().await.unwrap() == 1
    })
    .await;

    // It produces again, and prunes the blocks that pass the depth in this run: those and
    // no other, so the count is of this run's blocks.
    chain.mine_payment(&ports, &producer, &payer, 4).await;
    let second_run_height = Height(chain.head().height.0 + SECOND_RUN_BLOCKS);
    chain.mine_to(&ports, &producer, second_run_height).await;
    let pruned_in_first_run = last_pruned;
    let last_pruned = wait_until_pruned(&producer, &chain, pruned_in_first_run).await;
    assert_eq!(
        chain.num_payments_in(pruned_in_first_run, last_pruned),
        2,
        "the fixture: the second run prunes the payment of each run that the first run kept"
    );
    assert_serves_the_newest_blocks_alone(&producer, ports.api(), &chain, last_pruned).await;
    assert_follows_and_keeps_everything(&follower, &producer, &chain, &payer).await;

    ports.stop().await;
    follower.shutdown().await;
    producer.shutdown().await;
}
