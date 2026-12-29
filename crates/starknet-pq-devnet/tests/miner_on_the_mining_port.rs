//! A miner on a producer's mining port makes the chain: a producer serves the mining calls
//! and makes no block alone; a miner that is no node, given the port and the producer's
//! cookie file, mines blocks that pay the miner's address; and a second node, connected to
//! the producer as a peer, accepts every one of them and holds the rewards at that address.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_pow::aux_pow::AUX_POW_CHAIN_ID;
use starknet_pq_proof_verifier::ProofFormat;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, FINALITY, ISSUANCE_SCHEDULE, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch, run};
use starknet_pq_devnet::mining_rpc_config::MiningRpcConfig;
use starknet_pq_devnet::rpc_miner::RpcMiner;
use starknet_pq_devnet::rpc_miner_config::{RpcMinerConfig, RpcMinerCredential};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::{ChainId, Height};
use tempfile::TempDir;

/// Expected hashes per block: under two of the miner's batches, so a block takes one thread
/// a fraction of a second.
const TEST_DIFFICULTY: u64 = 100_000;
/// Blocks on the second node's chain before the checks.
const TARGET_HEIGHT: Height = Height(5);
const WAIT: Duration = Duration::from_secs(120);
/// The number in the miner's address.
const MINER_ADDRESS_ID: u64 = 77;

/// A node of the test's network: a producer with the mining port on when `producer_dir` is
/// given, which is its data directory, and otherwise a node that produces nothing.
fn config(peers: Vec<SocketAddr>, producer_dir: Option<PathBuf>) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers,
        peer_names: vec![],
        seeds: vec![],
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_49"),
            difficulty: TEST_DIFFICULTY,
            fee_params: DEFAULT_FEE_PARAMS,
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: producer_dir.is_some(),
        status_interval: Duration::from_secs(1),
        // No deadline: the test stops the producer itself when it is done.
        run_for: None,
        mining_rpc: producer_dir.is_some().then(|| MiningRpcConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            // No credential but the cookie the producer writes in its data directory.
            auth: true,
            user_password: None,
            salted_hashes: vec![],
            cookie_file: None,
            target_name: TargetName::default(),
        }),
        data_dir: producer_dir,
        metrics_listen: None,
        api_listen: None,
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

/// What the producer printed so far, readable while `run` still writes to it.
#[derive(Clone, Default)]
struct Printed(Arc<Mutex<Vec<u8>>>);

impl Printed {
    /// Everything printed so far.
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// What follows `prefix` on the line that starts with it, polled until [`WAIT`] passes
    /// or the producer's run fails.
    async fn wait_after(&self, prefix: &str) -> String {
        let started = Instant::now();
        loop {
            let printed = self.text();
            // Whole lines only: a line is written in pieces, and its end is its newline.
            let whole_lines = printed.rsplit_once('\n').map_or("", |(lines, _)| lines);
            let after = |prefix: &str| {
                whole_lines
                    .lines()
                    .find_map(|line| line.strip_prefix(prefix).map(str::to_string))
            };
            if let Some(found) = after(prefix) {
                return found;
            }
            assert!(
                after(RUN_FAILED).is_none() && started.elapsed() < WAIT,
                "no `{prefix}` line from the producer, which printed:\n{printed}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What starts the line the test writes when the producer's run ends with an error.
const RUN_FAILED: &str = "run failed: ";

/// Polls `check` until it returns `None`, failing after [`WAIT`] with the step's name and
/// what `check` last saw.
async fn wait_for<F, Fut>(step: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let started = Instant::now();
    while let Some(seen) = check().await {
        assert!(
            started.elapsed() < WAIT,
            "timed out waiting for {step}; last seen: {seen}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_miner_on_the_mining_port_mines_blocks_a_second_node_accepts_and_is_paid_for() {
    // The producer, as the process runs it: its addresses are what it prints.
    let producer_dir = TempDir::new().unwrap();
    let producer_config = config(vec![], Some(producer_dir.path().to_path_buf()));
    let printed = Printed::default();
    let mut out = printed.clone();
    let producer = tokio::spawn(async move {
        // A run that fails says why where the test reads what the producer printed.
        if let Err(error) = run(&producer_config, &mut out).await {
            writeln!(out, "{RUN_FAILED}{error}").unwrap();
        }
    });
    let producer_addr: SocketAddr = printed.wait_after("listening on ").await.parse().unwrap();
    let mining_addr: SocketAddr = printed
        .wait_after("mining calls on ")
        .await
        .parse()
        .unwrap();
    let cookie_file = PathBuf::from(printed.wait_after("mining cookie in ").await);

    let second_node = launch(&config(vec![producer_addr], None)).await.unwrap();
    wait_for("the second node connected to the producer", || async {
        let num_peers = second_node.handle().num_peers().await.unwrap();
        (num_peers != 1).then(|| format!("{num_peers} peers"))
    })
    .await;

    // Without a miner nobody mines the producer's candidates: the chain stays at genesis,
    // over a time in which the miner below makes several blocks.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !producer.is_finished(),
        "the producer stopped before any miner called it; it printed:\n{}",
        printed.text()
    );
    assert_eq!(
        second_node.handle().head().await.unwrap().height,
        Height::GENESIS,
        "a block was made with no miner"
    );

    let miner_address = reward_address(MINER_ADDRESS_ID);
    let miner = RpcMiner::launch(RpcMinerConfig {
        endpoint: JsonRpcEndpoint::from_url(&format!("http://{mining_addr}/")).unwrap(),
        credential: RpcMinerCredential::CookieFile(cookie_file),
        reward_address: miner_address,
        num_threads: Some(1.try_into().unwrap()),
        metrics_listen: None,
        // Of the miner's process, which this test does not run.
        status_interval: Duration::from_secs(1),
        run_for: None,
        verbose: false,
    })
    .expect("the miner starts with the producer's cookie file");
    // The miner counts a proof when the producer's answer reaches it, which may be after the
    // second node has the block: both are waited for.
    wait_for(
        "the second node's chain at the target height on the miner's accepted proofs",
        || async {
            let height = second_node.handle().head().await.unwrap().height;
            (height < TARGET_HEIGHT || miner.status().proofs_accepted < TARGET_HEIGHT.0).then(
                || {
                    format!(
                        "the second node at height {}, the producer {}, the miner: {}",
                        height.0,
                        if producer.is_finished() {
                            "stopped"
                        } else {
                            "running"
                        },
                        miner.status()
                    )
                },
            )
        },
    )
    .await;
    let miner_status = miner.status();
    assert_eq!(miner_status.proofs_refused, 0, "{miner_status}");
    // No more blocks: what follows reads a chain that stands still but for a proof that
    // was on its way.
    drop(miner);

    // The miner's address holds the reward of every block of the second node's chain. The
    // balance and the head it belongs to are read together, so no wait is needed.
    let at_head = second_node
        .handle()
        .account_at_head(miner_address, false)
        .await
        .unwrap();
    assert_eq!(
        at_head.record.balance,
        ISSUANCE_SCHEDULE.minted_by(at_head.head.height),
        "the miner's balance at height {}",
        at_head.head.height.0
    );

    // The second node's chain, from its head down to genesis: every block pays the miner and
    // carries an AuxPoW with the work of the block's target.
    let head = second_node.handle().head().await.unwrap();
    let mut block_hash = head.hash;
    let mut num_blocks = 0u64;
    loop {
        let stored = second_node
            .handle()
            .header(block_hash)
            .await
            .unwrap()
            .expect("a block of the chain is stored");
        let aux_pow = second_node.handle().aux_pow(block_hash).await.unwrap();
        if stored.height == Height::GENESIS {
            assert_eq!(aux_pow, None, "genesis has no AuxPoW");
            break;
        }
        let aux_pow = aux_pow.expect("every block but genesis has an AuxPoW");
        assert_eq!(
            aux_pow.check(
                &block_hash,
                AUX_POW_CHAIN_ID,
                stored.header.difficulty_target
            ),
            Ok(()),
            "the AuxPoW of the block at height {}",
            stored.height.0
        );
        assert_eq!(
            stored.header.reward_address, miner_address,
            "the block at height {}",
            stored.height.0
        );
        num_blocks += 1;
        block_hash = stored.header.parent_hash;
    }
    assert_eq!(num_blocks, head.height.0);
    assert!(head.height >= TARGET_HEIGHT);

    second_node.shutdown().await;
    assert!(
        !producer.is_finished(),
        "the producer stopped while it was mined on; it printed:\n{}",
        printed.text()
    );
    // The stop of a producer with the port is `mining_port.rs`'s to check.
    producer.abort();
}
