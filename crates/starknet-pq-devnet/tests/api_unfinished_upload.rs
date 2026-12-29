//! Exercise the JSON-RPC API over TCP. An unfinished upload and an idle keep-alive
//! connection each release their slot at the corresponding deadline.

use starknet_pq_proof_verifier::ProofFormat;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use starknet_pq_api::api_server::{ApiLimits, serve};
use starknet_pq_devnet::chain_params::{DEVNET_PARAMS, FINALITY};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, api_network_info, launch};
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Builder;

/// How long each step may take before the test fails.
const WAIT: Duration = Duration::from_secs(20);
const REQUEST_BODY_TIMEOUT: Duration = Duration::from_secs(3);
const CALL: &str = r#"{"jsonrpc":"2.0","id":1,"method":"spq_getHead"}"#;

fn config() -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers: vec![],
        peer_names: vec![],
        seeds: vec![],
        params: DEVNET_PARAMS,
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: false,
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
        proof_format: ProofFormat::Standard,
        replace_proven_signatures: false,
        retention: Retention::full_archive(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// Sends the head of a call whose body is [`CALL`], with `extra_header` as a whole line.
async fn send_head(api_addr: SocketAddr, extra_header: &str) -> TcpStream {
    let mut stream = TcpStream::connect(api_addr)
        .await
        .expect("the API takes a connection");
    let head = format!(
        "POST /v0 HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n{extra_header}\r\n",
        CALL.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .expect("the head of a call is sent");
    stream
}

/// Starts a call and sends the first byte of its body alone. The server is reading the body
/// when this returns: it asks for the body, with `100 Continue`, when it starts to.
async fn start_upload(api_addr: SocketAddr) -> TcpStream {
    let mut stream = send_head(api_addr, "Expect: 100-continue\r\n").await;
    let awaited = "the server asks for the body of the unfinished upload";
    assert_eq!(
        next_line(&mut stream, awaited).await,
        "HTTP/1.1 100 Continue"
    );
    assert_eq!(next_line(&mut stream, awaited).await, "");
    stream
        .write_all(&CALL.as_bytes()[..1])
        .await
        .expect("the first byte of the unfinished upload is sent");
    stream
}

/// The status line of the answer to a whole call.
async fn status_of_call(api_addr: SocketAddr) -> String {
    let mut stream = send_head(api_addr, "").await;
    stream
        .write_all(CALL.as_bytes())
        .await
        .expect("the body of a whole call is sent");
    next_line(&mut stream, "a whole call is answered").await
}

/// The next line on `stream`, without its end. Fails the test with `awaited`, what the line
/// shows, if the connection ends before the line does or the line is not whole within [`WAIT`].
async fn next_line(stream: &mut TcpStream, awaited: &str) -> String {
    let mut line = Vec::new();
    tokio::time::timeout(WAIT, async {
        while !line.ends_with(b"\r\n") {
            line.push(stream.read_u8().await.expect(awaited));
        }
    })
    .await
    .expect(awaited);
    String::from_utf8(line)
        .expect(awaited)
        .trim_end()
        .to_owned()
}

/// Makes whole calls until one is served.
async fn wait_until_served(api_addr: SocketAddr) {
    let started = Instant::now();
    loop {
        let status = status_of_call(api_addr).await;
        if status == "HTTP/1.1 200 OK" {
            return;
        }
        assert!(
            started.elapsed() < WAIT,
            "no call was served within {WAIT:?}; the last: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_zero_idle_timeout_is_refused_before_serving() {
    let node = launch(&config()).await.unwrap();
    let result = serve(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        node.handle().clone(),
        api_network_info(NetworkChoice::Devnet, &DEVNET_PARAMS, &[]),
        DEVNET_PARAMS.upgrades,
        ApiLimits {
            idle_timeout: Duration::ZERO,
            ..ApiLimits::default()
        },
    );
    let Err(error) = result else {
        panic!("a zero idle timeout must not start a server");
    };
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "idle_timeout must be positive");
    node.shutdown().await;
}

#[test]
fn the_api_outlives_the_runtime_that_bound_its_listener() {
    let binding_runtime = Builder::new_current_thread().enable_io().build().unwrap();
    let listener = binding_runtime
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let serving_runtime = Builder::new_current_thread().enable_all().build().unwrap();
    serving_runtime.block_on(async {
        let node = launch(&config()).await.unwrap();
        let api = node.serve_api(&DEVNET_PARAMS, listener).unwrap();
        binding_runtime.shutdown_background();
        let status = tokio::time::timeout(WAIT, status_of_call(api.local_addr()))
            .await
            .expect("the serving runtime accepts a call after the binding runtime stops");
        assert_eq!(status, "HTTP/1.1 200 OK");
        api.stop().await;
        node.shutdown().await;
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_upload_is_answered_408_at_the_limit_and_other_calls_are_served_again() {
    let node = launch(&config()).await.unwrap();
    let limits = ApiLimits {
        max_connections: 1,
        request_body_timeout: REQUEST_BODY_TIMEOUT,
        ..ApiLimits::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = serve(
        listener,
        node.handle().clone(),
        api_network_info(NetworkChoice::Devnet, &DEVNET_PARAMS, &[]),
        DEVNET_PARAMS.upgrades,
        limits,
    )
    .unwrap();
    let api_addr = api.local_addr();

    let started = Instant::now();
    let mut unfinished = start_upload(api_addr).await;
    assert_eq!(
        status_of_call(api_addr).await,
        "HTTP/1.1 429 Too Many Requests"
    );

    let mut answer = String::new();
    tokio::time::timeout(WAIT, unfinished.read_to_string(&mut answer))
        .await
        .expect("the unfinished upload is answered and its connection closed")
        .expect("the answer to the unfinished upload is read");
    let elapsed = started.elapsed();
    assert!(elapsed >= REQUEST_BODY_TIMEOUT, "{elapsed:?}");
    // The limit is the one the server was given, not the default.
    assert!(
        elapsed < ApiLimits::default().request_body_timeout,
        "{elapsed:?}"
    );
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
        "{head}"
    );
    // A web page can read the answer, as every answer of the API.
    assert!(head.contains("access-control-allow-origin: *"), "{head}");
    assert_eq!(body, "");

    wait_until_served(api_addr).await;
}

/// A node with no peers answers the health check with 503 and keeps the connection.
async fn health_check(stream: &mut TcpStream) {
    const EXPECTED: &[u8] = br#"{"status":"no_pool_peer","head_height":"0","peers":0}"#;
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .expect("the health check is sent");
    assert_eq!(
        next_line(stream, "health status").await,
        "HTTP/1.1 503 Service Unavailable"
    );
    while !next_line(stream, "health header").await.is_empty() {}
    let mut body = [0; EXPECTED.len()];
    stream
        .read_exact(&mut body)
        .await
        .expect("the full health response is read");
    assert_eq!(body, EXPECTED);
}

#[tokio::test]
async fn an_idle_health_connection_counts_until_closed_then_frees_its_slot() {
    let node = launch(&config()).await.unwrap();
    let limits = ApiLimits {
        max_open_connections: 1,
        idle_timeout: Duration::from_secs(2),
        ..ApiLimits::default()
    };
    let api = serve(
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        node.handle().clone(),
        api_network_info(NetworkChoice::Devnet, &DEVNET_PARAMS, &[]),
        DEVNET_PARAMS.upgrades,
        limits,
    )
    .unwrap();
    let address = api.local_addr();
    tokio::time::timeout(WAIT, async {
        let mut health_connection = TcpStream::connect(address).await.unwrap();
        health_check(&mut health_connection).await;
        let mut excess_connection = TcpStream::connect(address).await.unwrap();
        let mut byte = [0];
        // A socket admitted by mistake would also close once its own idle timer expires.
        let bytes_read =
            tokio::time::timeout(limits.idle_timeout / 2, excess_connection.read(&mut byte))
                .await
                .expect("the listener refuses the excess connection before it can time out")
                .unwrap();
        assert_eq!(bytes_read, 0);

        // The original connection can still be reused. Its next idle wait starts afresh.
        let started = Instant::now();
        health_check(&mut health_connection).await;
        assert_eq!(health_connection.read(&mut byte).await.unwrap(), 0);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= limits.idle_timeout,
            "health connection closed after {elapsed:?}, expected at least {:?}",
            limits.idle_timeout
        );
        assert_eq!(status_of_call(address).await, "HTTP/1.1 200 OK");
        api.stop().await;
    })
    .await
    .expect("an excess connection closes, the idle one expires and a new call succeeds");
    node.shutdown().await;
}
