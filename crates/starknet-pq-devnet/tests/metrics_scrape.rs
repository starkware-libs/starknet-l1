//! A monitoring system scrapes a running process: `run` with a metrics address prints where
//! the endpoint is, and a `GET /metrics` there is answered with the process's figures in the
//! Prometheus text format, while other requests and connections that send no request are
//! turned away without stopping the process. Connections beyond the endpoint's limit are closed
//! unanswered, and the endpoint answers again once they are gone. A producer that mines on disk
//! reports the blocks that joined its chain, their intervals and the size of its database. A
//! process built on the devnet, such as a prover, names its own role, adds its lines to every
//! scrape, and runs a task on the node's handle that stops with the process, however the
//! process ends; a task that stops first ends the process with its reason.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use starknet_pq_proof_verifier::ProofFormat;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_devnet::chain_params::{
    ChainParams, DEFAULT_FEE_PARAMS, DEFAULT_GENESIS_TIMESTAMP, DEVNET_PARAMS, FINALITY,
    reward_address,
};
use starknet_pq_devnet::devnet_producer::{
    DATABASE_NAME, DevnetConfig, RunExtras, TaskStopped, run, run_with,
};
use starknet_pq_devnet::metrics_endpoint::{MAX_CONCURRENT_SCRAPES, MAX_REQUEST_BYTES, Role};
use starknet_pq_devnet::mining_rpc_config::MiningRpcConfig;
use starknet_pq_devnet::rpc_miner::RpcMiner;
use starknet_pq_devnet::rpc_miner_config::{RpcMinerConfig, RpcMinerCredential};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::units::ChainId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const WAIT: Duration = Duration::from_secs(120);

/// What the process printed so far, readable while `run` still writes to it.
#[derive(Clone, Default)]
struct Printed(Arc<Mutex<Vec<u8>>>);

impl Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Printed {
    /// The address in the `metrics on` line, once it is printed.
    fn metrics_addr(&self) -> Option<SocketAddr> {
        let printed = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        printed
            .lines()
            .find_map(|line| line.strip_prefix("metrics on ")?.parse().ok())
    }

    /// The address in the `mining calls on` line, once the whole line is printed.
    fn mining_addr(&self) -> Option<SocketAddr> {
        let printed = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let (whole_lines, _) = printed.rsplit_once('\n')?;
        whole_lines
            .lines()
            .find_map(|line| line.strip_prefix("mining calls on ")?.parse().ok())
    }
}

/// A node alone on its network that does not mine: its chain stays at genesis.
fn relay_config() -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers: vec![],
        peer_names: vec![],
        seeds: vec![],
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_77"),
            difficulty: 100_000,
            fee_params: DEFAULT_FEE_PARAMS,
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: false,
        data_dir: None,
        metrics_listen: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
        api_listen: None,
        mining_rpc: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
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

/// Sends `request` and returns the whole answer, up to the connection's close.
async fn exchange(metrics_addr: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(metrics_addr).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

/// The value of the sample whose name and labels are `series`.
fn sample<'a>(exposition: &'a str, series: &str) -> &'a str {
    exposition
        .lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no sample of {series} in:\n{exposition}"))
}

async fn scrape_a_relay_at_genesis(printed: Printed) {
    let started = Instant::now();
    let metrics_addr = loop {
        if let Some(metrics_addr) = printed.metrics_addr() {
            break metrics_addr;
        }
        assert!(started.elapsed() < WAIT, "no `metrics on` line");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let answer = exchange(metrics_addr, b"GET /metrics HTTP/1.1\r\nHost: node\r\n\r\n").await;
    let (head, exposition) = answer.split_once("\r\n\r\n").unwrap();
    let mut head_lines = head.split("\r\n");
    assert_eq!(head_lines.next(), Some("HTTP/1.1 200 OK"));
    assert_eq!(
        head_lines.collect::<Vec<_>>(),
        vec![
            "Content-Type: text/plain; version=0.0.4; charset=utf-8".to_string(),
            format!("Content-Length: {}", exposition.len()),
            "Connection: close".to_string(),
        ]
    );
    assert_eq!(
        sample(exposition, "spq_info{chain_id=\"DEV_77\",role=\"node\"}"),
        "1"
    );
    assert_eq!(sample(exposition, "spq_difficulty_hashes"), "100001");
    assert_eq!(sample(exposition, "spq_chain_height"), "0");
    assert_eq!(
        sample(exposition, "spq_chain_head_timestamp_seconds"),
        DEFAULT_GENESIS_TIMESTAMP.to_string()
    );
    assert_eq!(sample(exposition, "spq_chain_head_gas_used"), "0");
    assert_eq!(sample(exposition, "spq_chain_gas"), "0");
    assert_eq!(sample(exposition, "spq_peers"), "0");
    assert_eq!(sample(exposition, "spq_pool_txs"), "0");
    assert_eq!(sample(exposition, "spq_signatures_verified_total"), "0");
    // The process started within this test.
    let start_time: u64 = sample(exposition, "spq_process_start_time_seconds")
        .parse()
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        (now - WAIT.as_secs()..=now).contains(&start_time),
        "{start_time}"
    );
    // No transaction simulator in this process.
    assert!(!exposition.contains("spq_tx_simulator_"));
    // Alone at genesis: no block joined, no message was carried, and nothing is on disk.
    assert_eq!(sample(exposition, "spq_chain_blocks_connected_total"), "0");
    assert_eq!(sample(exposition, "spq_chain_txs_connected_total"), "0");
    assert_eq!(sample(exposition, "spq_block_interval_seconds_count"), "0");
    assert_eq!(
        sample(exposition, "spq_block_interval_seconds_bucket{le=\"+Inf\"}"),
        "0"
    );
    assert_eq!(
        sample(
            exposition,
            "spq_messages_total{message=\"Handshake\",direction=\"sent\"}"
        ),
        "0"
    );
    assert_eq!(
        sample(
            exposition,
            "spq_message_handling_seconds_total{message=\"Txs\"}"
        ),
        "0.000000000"
    );
    // A process that keeps its chain in memory has no figure of a database.
    assert!(!exposition.contains("spq_storage_"));
    // A node that keeps everything prunes nothing.
    assert_eq!(sample(exposition, "spq_prune_batches_total"), "0");
    assert_eq!(sample(exposition, "spq_prune_lag_blocks"), "0");

    // Every scrape reads the figures again: the head is the same one.
    let again = exchange(metrics_addr, b"GET /metrics HTTP/1.0\r\n\r\n").await;
    assert_eq!(
        sample(&again, "spq_chain_head_hash_prefix"),
        sample(exposition, "spq_chain_head_hash_prefix")
    );

    let not_found = exchange(metrics_addr, b"GET / HTTP/1.1\r\n\r\n").await;
    assert!(
        not_found.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{not_found}"
    );
    let not_allowed = exchange(metrics_addr, b"DELETE /metrics HTTP/1.1\r\n\r\n").await;
    assert!(
        not_allowed.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
        "{not_allowed}"
    );
    // A head that never ends is cut off at the limit, and one cut short by the peer is not
    // taken for a whole request.
    let endless = exchange(metrics_addr, &vec![b'a'; MAX_REQUEST_BYTES]).await;
    assert!(
        endless.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "{endless}"
    );
    let mut cut_short = TcpStream::connect(metrics_addr).await.unwrap();
    cut_short
        .write_all(b"GET /metrics HTTP/1.1\r\n")
        .await
        .unwrap();
    cut_short.shutdown().await.unwrap();
    let mut answer = String::new();
    cut_short.read_to_string(&mut answer).await.unwrap();
    assert!(
        answer.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "{answer}"
    );

    // Connections that send nothing do not keep a scrape from being answered.
    let mut silent_connections = Vec::new();
    for _ in 0..4 {
        silent_connections.push(TcpStream::connect(metrics_addr).await.unwrap());
    }
    let answer = exchange(metrics_addr, b"GET /metrics HTTP/1.1\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");

    // With every slot held by a silent connection, the next one is closed unanswered.
    // Connections are accepted in the order they were made, so the slots are taken first.
    while silent_connections.len() < MAX_CONCURRENT_SCRAPES {
        silent_connections.push(TcpStream::connect(metrics_addr).await.unwrap());
    }
    let mut turned_away = TcpStream::connect(metrics_addr).await.unwrap();
    let mut answer = String::new();
    // The close arrives as an end of stream, or as a reset.
    let _ = turned_away.read_to_string(&mut answer).await;
    assert_eq!(answer, "");
    // Once they are gone, scrapes are answered again.
    drop(silent_connections);
    let started = Instant::now();
    loop {
        let mut stream = TcpStream::connect(metrics_addr).await.unwrap();
        let mut answer = String::new();
        let sent = stream.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").await;
        let received = stream.read_to_string(&mut answer).await;
        if sent.is_ok() && received.is_ok() && !answer.is_empty() {
            assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
            break;
        }
        assert!(started.elapsed() < WAIT, "scrapes stayed refused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scrape_reads_the_figures_of_a_running_process() {
    let printed = Printed::default();
    let config = relay_config();
    let mut out = printed.clone();
    tokio::select! {
        stopped = run(&config, &mut out) => panic!("the process stopped: {:?}", stopped.map(|_| ())),
        () = scrape_a_relay_at_genesis(printed) => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_built_on_the_devnet_adds_its_role_its_lines_its_status_and_its_task() {
    let printed = Printed::default();
    let config = DevnetConfig {
        run_for: Some(Duration::from_secs(3)),
        ..relay_config()
    };
    // The task reports the head its handle reads, then holds `alive` until it is stopped.
    let alive = Arc::new(());
    let task_alive = Arc::clone(&alive);
    let (head_sender, head_receiver) = tokio::sync::oneshot::channel();
    let extras = RunExtras {
        role: Some(Role::Prover),
        extra_metrics: Some(Arc::new(|| {
            "# HELP spq_extra_total An added line.\n# TYPE spq_extra_total counter\nspq_extra_total 7\n"
                .to_string()
        })),
        extra_status: Some(Arc::new(|| "extra: 7".to_string())),
        on_launch: Some(Box::new(move |handle| {
            tokio::spawn(async move {
                let _held = task_alive;
                let _ = head_sender.send(handle.head().await.unwrap().height.0);
                std::future::pending::<TaskStopped>().await
            })
        })),
    };
    let mut out = printed.clone();
    let (stopped, exposition) = tokio::join!(run_with(&config, &mut out, extras), async {
        let metrics_addr = wait_for_metrics_addr(&printed).await;
        scrape(metrics_addr).await
    });
    stopped.expect("the process ran for its time");
    assert_eq!(
        sample(&exposition, "spq_info{chain_id=\"DEV_77\",role=\"prover\"}"),
        "1"
    );
    assert_eq!(sample(&exposition, "spq_extra_total"), "7");
    assert!(
        exposition.ends_with("spq_extra_total 7\n"),
        "added after the rest"
    );
    // Every status line, the last one included, ends with what the process adds.
    let printed = String::from_utf8(printed.0.lock().unwrap().clone()).unwrap();
    let status_lines: Vec<&str> = printed
        .lines()
        .filter(|line| line.starts_with("h="))
        .collect();
    assert!(!status_lines.is_empty(), "{printed}");
    for line in status_lines {
        assert!(line.ends_with(" | extra: 7"), "{line}");
    }
    assert_eq!(head_receiver.await, Ok(0), "the task read the node's head");
    let started = Instant::now();
    while Arc::strong_count(&alive) > 1 {
        assert!(started.elapsed() < WAIT, "the task outlived the process");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A node alone writes `connections: none` after each status line, the last one included,
/// when it is asked to, and no such line when it is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_writes_its_connections_after_each_status_line_only_when_asked() {
    for log_connections in [true, false] {
        let config = DevnetConfig {
            run_for: Some(Duration::from_secs(3)),
            log_connections,
            ..relay_config()
        };
        let mut out = Vec::new();
        run(&config, &mut out).await.unwrap();
        let printed = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = printed.lines().collect();
        // At least one of the status interval, and the last one.
        let num_status_lines = lines.iter().filter(|line| line.starts_with("h=")).count();
        assert!(num_status_lines >= 2, "{printed}");
        let num_followed = lines
            .windows(2)
            .filter(|pair| pair[0].starts_with("h=") && pair[1] == "connections: none")
            .count();
        let num_connections_lines = lines
            .iter()
            .filter(|line| line.starts_with("connections:"))
            .count();
        let num_expected = if log_connections { num_status_lines } else { 0 };
        assert_eq!(num_followed, num_expected, "{printed}");
        assert_eq!(num_connections_lines, num_expected, "{printed}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_that_stops_ends_the_process_with_its_reason() {
    let config = DevnetConfig {
        run_for: Some(10 * WAIT),
        ..relay_config()
    };
    let extras = RunExtras {
        on_launch: Some(Box::new(|_handle| {
            tokio::spawn(async { TaskStopped::from(io::Error::other("the proving thread died")) })
        })),
        ..RunExtras::default()
    };
    let mut out = Vec::new();
    let stopped = tokio::time::timeout(WAIT, run_with(&config, &mut out, extras))
        .await
        .expect("the process ends when its task does, not at its time");
    let error = stopped.map(|_| ()).unwrap_err();
    assert!(
        matches!(&error, starknet_pq_producer::runner::RunError::Io(_)),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "the process's task stopped: the proving thread died"
    );
}

/// Output that cannot be written, as to a closed pipe.
struct Unwritable;

impl Write for Unwritable {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(io::Error::from(io::ErrorKind::BrokenPipe))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_that_fails_after_its_launch_stops_its_task_and_its_node() {
    // The launch hands out the node's handle; the task holds `alive` until it is stopped.
    let alive = Arc::new(());
    let task_alive = Arc::clone(&alive);
    let (handle_sender, handle_receiver) = tokio::sync::oneshot::channel();
    let extras = RunExtras {
        on_launch: Some(Box::new(move |handle| {
            let _ = handle_sender.send(handle);
            tokio::spawn(async move {
                let _held = task_alive;
                std::future::pending::<TaskStopped>().await
            })
        })),
        ..RunExtras::default()
    };
    // The first line after the launch cannot be written.
    let error = run_with(&relay_config(), &mut Unwritable, extras)
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(
        matches!(&error, starknet_pq_producer::runner::RunError::Io(io_error)
            if io_error.kind() == io::ErrorKind::BrokenPipe),
        "{error}"
    );
    let started = Instant::now();
    while Arc::strong_count(&alive) > 1 {
        assert!(started.elapsed() < WAIT, "the task outlived the process");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let handle = handle_receiver.await.expect("the node was launched");
    assert!(
        handle.head().await.is_err(),
        "the node outlived the process"
    );
}

#[tokio::test]
async fn a_taken_metrics_address_fails_the_start() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = DevnetConfig {
        metrics_listen: Some(taken.local_addr().unwrap()),
        api_listen: None,
        mining_rpc: None,
        ..relay_config()
    };
    let mut out = Vec::new();
    let error = run(&config, &mut out).await.unwrap_err();
    assert!(
        matches!(&error, starknet_pq_producer::runner::RunError::Io(io_error)
            if io_error.kind() == io::ErrorKind::AddrInUse),
        "{error}"
    );
    // Nothing was started before the failure.
    assert_eq!(out, b"");
}

/// One scrape of `metrics_addr`: the exposition, without the response's head.
async fn scrape(metrics_addr: SocketAddr) -> String {
    let answer = exchange(metrics_addr, b"GET /metrics HTTP/1.1\r\n\r\n").await;
    let (head, exposition) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    exposition.to_string()
}

async fn wait_for_metrics_addr(printed: &Printed) -> SocketAddr {
    let started = Instant::now();
    loop {
        if let Some(metrics_addr) = printed.metrics_addr() {
            return metrics_addr;
        }
        assert!(started.elapsed() < WAIT, "no `metrics on` line");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Starts a miner on the mining calls of the producer that prints to `printed`, scrapes the
/// producer until it has three blocks, then checks what the chain's figures say about them.
async fn scrape_a_producer_on_disk(printed: Printed, database_path: PathBuf) {
    let metrics_addr = wait_for_metrics_addr(&printed).await;
    let started = Instant::now();
    let mining_addr = loop {
        if let Some(mining_addr) = printed.mining_addr() {
            break mining_addr;
        }
        assert!(started.elapsed() < WAIT, "no `mining calls on` line");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let miner = RpcMiner::launch(RpcMinerConfig {
        endpoint: JsonRpcEndpoint::from_url(&format!("http://{mining_addr}/")).unwrap(),
        credential: RpcMinerCredential::None,
        // The producer's own address, so that the blocks count as its own.
        reward_address: reward_address(1),
        num_threads: Some(NonZeroU16::MIN),
        metrics_listen: None,
        status_interval: Duration::from_secs(1),
        run_for: None,
        verbose: false,
    })
    .unwrap();
    let started = Instant::now();
    let exposition = loop {
        let exposition = scrape(metrics_addr).await;
        let height: u64 = sample(&exposition, "spq_chain_height").parse().unwrap();
        if height >= 3 {
            break exposition;
        }
        assert!(started.elapsed() < WAIT, "three blocks were not mined");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let number = |series: &str| -> u64 { sample(&exposition, series).parse().unwrap() };
    let height = number("spq_chain_height");
    // Alone, the producer has no reorg: every block of the chain joined once, and each was
    // measured against its parent. The producer keeps mining while the scrape reads its
    // figures one after the other, the height first, so the later ones may be a few blocks
    // ahead of it, never behind.
    let since_the_height = height..=height + 5;
    let blocks_connected = number("spq_chain_blocks_connected_total");
    assert!(
        since_the_height.contains(&blocks_connected),
        "{blocks_connected} at {height}"
    );
    assert_eq!(number("spq_chain_blocks_disconnected_total"), 0);
    assert_eq!(number("spq_chain_txs_connected_total"), 0);
    // Every block but the first, whose parent is genesis.
    let num_intervals = number("spq_block_interval_seconds_count");
    assert!(
        since_the_height.contains(&(num_intervals + 1)),
        "{num_intervals} at {height}"
    );
    // Seconds apart, not the year since the genesis timestamp.
    let intervals_sum = number("spq_block_interval_seconds_sum");
    assert!(intervals_sum <= WAIT.as_secs(), "{intervals_sum}");
    assert_eq!(
        number("spq_block_interval_seconds_bucket{le=\"+Inf\"}"),
        num_intervals
    );
    // Read together with the height.
    assert_eq!(number("spq_chain_own_blocks"), height);
    // The miner mined its blocks. It counts a proof once the producer's answer reaches it, after the block is stored.
    let started = Instant::now();
    let mining = loop {
        let mining = miner.status();
        if mining.proofs_accepted >= height {
            break mining;
        }
        assert!(started.elapsed() < WAIT, "{mining} at {height}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(mining.hashes >= mining.proofs_accepted, "{mining}");
    assert_eq!(
        sample(&exposition, "spq_info{chain_id=\"DEV_77\",role=\"node\"}"),
        "1"
    );
    // The files of the database are what the scrape measured. They only grow in a run this short.
    let on_disk: u64 = std::fs::read_dir(&database_path)
        .unwrap()
        .map(|file| file.unwrap().metadata().unwrap().len())
        .sum();
    let reported = number("spq_storage_file_bytes");
    assert!(
        reported > 0 && reported <= on_disk,
        "{reported} of {on_disk}"
    );
    // With a database come the durations of its writes that connect a block, and this node
    // prunes nothing of it.
    assert!(exposition.contains("# TYPE spq_storage_connect_write_seconds histogram\n"));
    assert_eq!(number("spq_prune_batches_total"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mining_producer_on_disk_reports_its_blocks_and_its_storage() {
    let data_dir = tempfile::TempDir::new().unwrap();
    let printed = Printed::default();
    let config = DevnetConfig {
        produce_blocks: true,
        data_dir: Some(data_dir.path().to_path_buf()),
        // Loopback, for this test's own miner: every caller is served.
        mining_rpc: Some(MiningRpcConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            auth: false,
            user_password: None,
            salted_hashes: vec![],
            cookie_file: None,
            target_name: TargetName::default(),
        }),
        ..relay_config()
    };
    let database_path = data_dir.path().join(DATABASE_NAME);
    let mut out = printed.clone();
    tokio::select! {
        stopped = run(&config, &mut out) => panic!("the process stopped: {:?}", stopped.map(|_| ())),
        () = scrape_a_producer_on_disk(printed, database_path) => {}
    }
}
