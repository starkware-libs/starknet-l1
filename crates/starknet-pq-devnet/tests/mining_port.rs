//! The mining calls' port of a running node: with a data directory and no other credential
//! the node writes a cookie file there, the port serves a caller that presents the cookie and
//! refuses one that does not, and the port and the file go when the node stops. A producer's
//! port hands the miner crate's client a candidate and stores the block of the proof it
//! brings back.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_api::aux_calls::TargetName;
use starknet_pq_devnet::chain_params::{
    BLOCK_REWARD, ChainParams, DEFAULT_FEE_PARAMS, DEVNET_PARAMS, reward_address,
};
use starknet_pq_devnet::devnet_producer::{DevnetConfig, launch, run};
use starknet_pq_devnet::mining_rpc_config::MiningRpcConfig;
use starknet_pq_devnet::testnet_preset::NetworkChoice;
use starknet_pq_json_rpc_client::json_rpc_endpoint::JsonRpcEndpoint;
use starknet_pq_ledger_core::Encode as _;
use starknet_pq_miner::aux_block::AuxBlock;
use starknet_pq_miner::aux_rpc_client::{AuxRpcClient, AuxRpcError};
use starknet_pq_miner::aux_rpc_credentials::AuxRpcCredentials;
use starknet_pq_miner::hashing_thread::{AuxWork, ExtraNonceRun, HashingThread, StepOutcome};
use starknet_pq_p2p::pruning::PruneBatchTxs;
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::scheme_set::SchemeSet;
use starknet_pq_p2p::transaction::SignatureScheme;
use starknet_pq_p2p::units::ChainId;
use starknet_pq_pow::aux_pow::{AUX_POW_CHAIN_ID, AuxPow};
use starknet_pq_producer::runner::RunError;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const WAIT: Duration = Duration::from_secs(60);

/// A node of a network of its own that produces no blocks, with the mining port on.
fn config(data_dir: Option<PathBuf>, mining_rpc: MiningRpcConfig) -> DevnetConfig {
    DevnetConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        peers: vec![],
        peer_names: vec![],
        params: ChainParams {
            chain_id: ChainId::from_static("DEV_46"),
            difficulty: 100_000,
            fee_params: DEFAULT_FEE_PARAMS,
            schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
            block_interval_secs: 10,
            difficulty_half_life_blocks: None,
            ..DEVNET_PARAMS
        },
        network: NetworkChoice::Devnet,
        relay_txs: true,
        produce_blocks: false,
        status_interval: Duration::from_secs(1),
        run_for: Some(Duration::from_secs(4)),
        data_dir,
        storage_engine: Default::default(),
        metrics_listen: None,
        api_listen: None,
        mining_rpc: Some(mining_rpc),
        verbose: false,
        proof_format: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        inbound_tx_wait_secs: 1,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    }
}

/// The port with authentication on and no credential but the cookie.
fn cookie_port() -> MiningRpcConfig {
    MiningRpcConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        auth: true,
        user_password: None,
        salted_hashes: vec![],
        cookie_file: None,
        target_name: TargetName::default(),
    }
}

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
    /// What follows `prefix` on the line that starts with it, once the whole line is printed.
    fn after(&self, prefix: &str) -> Option<String> {
        let printed = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        // Whole lines only: a line is written in pieces, and its end is its newline.
        let (whole_lines, _) = printed.rsplit_once('\n')?;
        whole_lines
            .lines()
            .find_map(|line| line.strip_prefix(prefix).map(str::to_string))
    }

    /// [`Self::after`], polled until [`WAIT`] passes.
    async fn wait_after(&self, prefix: &str) -> String {
        let started = Instant::now();
        loop {
            if let Some(found) = self.after(prefix) {
                return found;
            }
            assert!(
                started.elapsed() < WAIT,
                "timed out waiting for the `{prefix}` line"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[test]
fn a_printed_value_is_found_only_once_its_line_ends() {
    let mut printed = Printed::default();
    write!(printed, "listening on 127.0.0.1:1\nmining calls on 127.0").unwrap();
    assert_eq!(printed.after("mining calls on "), None);
    write!(printed, ".0.1:9550").unwrap();
    assert_eq!(printed.after("mining calls on "), None);
    writeln!(printed).unwrap();
    assert_eq!(
        printed.after("mining calls on ").as_deref(),
        Some("127.0.0.1:9550")
    );
}

/// The first line of the answer to a JSON-RPC call on `mining_addr` with `authorization`
/// as a header line, and the whole answer.
async fn call(mining_addr: SocketAddr, authorization: Option<&str>) -> (String, String) {
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"createauxblock","params":[]}"#;
    call_with(mining_addr, authorization, body).await
}

/// The first line of the answer to the request body `body` on `mining_addr` with
/// `authorization` as a header line, and the whole answer.
async fn call_with(
    mining_addr: SocketAddr,
    authorization: Option<&str>,
    body: &str,
) -> (String, String) {
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{authorization}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let answer = tokio::time::timeout(WAIT, async {
        let mut stream = TcpStream::connect(mining_addr)
            .await
            .expect("the mining port is open while the node runs, within its 4 seconds");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        String::from_utf8(answer).unwrap()
    })
    .await
    .expect("the mining port answers within the deadline");
    let status_line = answer.lines().next().unwrap_or_default().to_string();
    (status_line, answer)
}

/// One scrape of `metrics_addr`: the exposition, without the response's head.
async fn scrape(metrics_addr: SocketAddr) -> String {
    let answer = tokio::time::timeout(WAIT, async {
        let mut stream = TcpStream::connect(metrics_addr).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        String::from_utf8(answer).unwrap()
    })
    .await
    .expect("the metrics endpoint answers within the deadline");
    let (head, exposition) = answer.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    exposition.to_string()
}

/// The value of an `Authorization` header for `user_colon_password`.
fn basic(user_colon_password: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::from("Basic ");
    for chunk in user_colon_password.chunks(3) {
        let mut group = [0u8; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        for position in 0..4 {
            if position <= chunk.len() {
                let index = (bits >> (18 - 6 * position)) & 0x3f;
                encoded.push(char::from(ALPHABET[usize::try_from(index).unwrap()]));
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

/// The miner crate's client of the port at `mining_addr`, with the credential in `cookie`,
/// the bytes of the cookie file.
fn client(mining_addr: SocketAddr, cookie: &[u8]) -> AuxRpcClient {
    let (user, password) = std::str::from_utf8(cookie)
        .unwrap()
        .split_once(':')
        .expect("a cookie is a user, a colon and a password");
    AuxRpcClient::new(
        JsonRpcEndpoint::from_url(&format!("http://{mining_addr}/")).unwrap(),
        Some(AuxRpcCredentials::from_user_and_password(user, password).unwrap()),
    )
}

/// An AuxPoW for `aux_block`, found as the miner's hashing thread finds one.
fn aux_pow_for(aux_block: &AuxBlock) -> AuxPow {
    let work = AuxWork {
        block_hash: aux_block.block_hash,
        target: aux_block.bits,
    };
    let extra_nonces = ExtraNonceRun::split(1, 1.try_into().unwrap())[0];
    let mut hashing_thread = HashingThread::new(work, extra_nonces, 4_096.try_into().unwrap());
    // The test's difficulty is 16 hashes a block, so a batch of 4,096 misses once in 2^381.
    match hashing_thread.step().outcome {
        StepOutcome::Found(aux_pow) => aux_pow,
        outcome => panic!("no AuxPoW in the first batch: {outcome:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_producer_hands_out_a_candidate_and_stores_the_block_of_its_proof() {
    let data_dir = TempDir::new().unwrap();
    let mut config = config(Some(data_dir.path().to_path_buf()), cookie_port());
    config.produce_blocks = true;
    config.params.difficulty = 16;
    // Long enough for a slow machine: the test stops the node itself when it is done.
    config.run_for = Some(WAIT);
    config.metrics_listen = Some(SocketAddr::from(([127, 0, 0, 1], 0)));
    let printed = Printed::default();
    let mut out = printed.clone();
    let process = tokio::spawn(async move { run(&config, &mut out).await.map(|_| ()) });
    let mining_addr: SocketAddr = printed
        .wait_after("mining calls on ")
        .await
        .parse()
        .unwrap();
    let cookie = std::fs::read(printed.wait_after("mining cookie in ").await)
        .expect("the cookie file is read while the node runs");
    let client = client(mining_addr, &cookie);

    // A candidate on genesis that pays the caller's address the block reward.
    let pool_address = reward_address(7);
    let first = client.create_aux_block(&pool_address).await.unwrap();
    assert_eq!(first.aux_pow_chain_id, AUX_POW_CHAIN_ID);
    assert_eq!(first.height.0, 1);
    // The reward in units of 10^-8 STRK, rounded down: the devnet's is below one of them.
    assert_eq!(first.coinbase_value, 0);
    // The full target is the compact one's.
    assert_eq!(first.full_target, first.bits.full());
    // The same address is handed the same candidate again, and another address another.
    assert_eq!(client.create_aux_block(&pool_address).await, Ok(first));
    let other = client.create_aux_block(&reward_address(8)).await.unwrap();
    assert_ne!(other.block_hash, first.block_hash);
    assert_eq!(other.previous_block_hash, first.previous_block_hash);

    let aux_pow = aux_pow_for(&first);
    let aux_pow_bytes = aux_pow.encode();
    // A proof for one candidate is no proof for another: `false`, and nothing is stored.
    assert_eq!(
        client
            .submit_aux_block(&other.block_hash, &aux_pow_bytes)
            .await,
        Ok(false)
    );
    // Bytes that are no proof, and a hash of no candidate.
    assert_eq!(
        client
            .submit_aux_block(&first.block_hash, &aux_pow_bytes[1..])
            .await,
        Err(AuxRpcError::AuxPowDecodeFailed)
    );
    assert_eq!(
        client
            .submit_aux_block(&first.previous_block_hash, &aux_pow_bytes)
            .await,
        Err(AuxRpcError::BlockHashUnknown)
    );
    assert_eq!(
        client.create_aux_block(&pool_address).await,
        Ok(first),
        "a refused proof changed the candidate"
    );

    // The proof of the candidate stores its block, and the next candidate extends it.
    assert_eq!(
        client
            .submit_aux_block(&first.block_hash, &aux_pow_bytes)
            .await,
        Ok(true)
    );
    let next = client.create_aux_block(&pool_address).await.unwrap();
    assert_eq!(next.previous_block_hash, first.block_hash);
    assert_eq!(next.height.0, 2);
    // The candidates of the old head are gone with it.
    assert_eq!(
        client
            .submit_aux_block(&first.block_hash, &aux_pow_bytes)
            .await,
        Err(AuxRpcError::BlockHashUnknown)
    );

    // The process's metrics count each call by its method, each proof by what became of
    // it, and no request as refused.
    let metrics_addr: SocketAddr = printed.wait_after("metrics on ").await.parse().unwrap();
    let metrics = scrape(metrics_addr).await;
    let mining_samples: Vec<&str> = metrics
        .lines()
        .filter(|line| line.starts_with("spq_mining_") && !line.ends_with(" 0"))
        .collect();
    assert_eq!(
        mining_samples,
        [
            "spq_mining_calls_total{method=\"createauxblock\"} 5",
            "spq_mining_calls_total{method=\"submitauxblock\"} 5",
            "spq_mining_submissions_total{outcome=\"stored\"} 1",
            "spq_mining_submissions_total{outcome=\"proof_fails\"} 1",
            "spq_mining_submissions_total{outcome=\"unknown_block\"} 2",
            "spq_mining_submissions_total{outcome=\"undecodable_proof\"} 1",
        ]
    );
    // The stop of a node is the other test's to check.
    process.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_told_the_name_answers_the_full_target_as_underscore_target() {
    let mut config = config(
        None,
        MiningRpcConfig {
            auth: false,
            target_name: TargetName::UnderscoreTarget,
            ..cookie_port()
        },
    );
    config.produce_blocks = true;
    config.run_for = Some(WAIT);
    let printed = Printed::default();
    let mut out = printed.clone();
    let process = tokio::spawn(async move { run(&config, &mut out).await.map(|_| ()) });
    let mining_addr: SocketAddr = printed
        .wait_after("mining calls on ")
        .await
        .parse()
        .unwrap();

    let body = format!(
        r#"{{"id":1,"method":"createauxblock","params":["0x{}"]}}"#,
        "07".repeat(32)
    );
    let (status_line, answer) = call_with(mining_addr, None, &body).await;
    assert_eq!(status_line, "HTTP/1.1 200 OK", "{answer}");
    let (_, answer_body) = answer.split_once("\r\n\r\n").unwrap();
    let answer: serde_json::Value = serde_json::from_str(answer_body).unwrap();
    let mut fields: Vec<&str> = answer["result"]
        .as_object()
        .expect("the result is an object")
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    // Namecoin's seven fields, with `_target` where the default answer has `target`, and the
    // exact credit, which is this port's own field.
    assert_eq!(
        fields,
        [
            "_target",
            "bits",
            "chainid",
            "coinbasevalue",
            "coinbasevaluebaseunits",
            "hash",
            "height",
            "previousblockhash"
        ]
    );
    assert_eq!(answer["result"]["_target"].as_str().map(str::len), Some(64));
    // The credit of a candidate on genesis is the block reward: a string of its base units,
    // and a whole number of units of 10^-8 STRK, of which the devnet's reward is none.
    assert_eq!(
        answer["result"]["coinbasevaluebaseunits"],
        BLOCK_REWARD.to_string()
    );
    assert_eq!(answer["result"]["coinbasevalue"], 0);
    assert!(answer["result"]["coinbasevalue"].is_u64());
    // The stop of a node is the other test's to check.
    process.abort();
}

/// The body of the answer to `getnetworkinfo` on `mining_addr`, as pool software calls it.
async fn network_info_body(mining_addr: SocketAddr) -> String {
    let body = r#"{"jsonrpc":"1.0","id":"1","method":"getnetworkinfo","params":[]}"#;
    let (status_line, answer) = call_with(mining_addr, None, body).await;
    assert_eq!(status_line, "HTTP/1.1 200 OK", "{answer}");
    let (_, answer_body) = answer.split_once("\r\n\r\n").unwrap();
    answer_body.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getnetworkinfo_answers_the_build_and_the_number_of_connected_peers() {
    let mut config = config(
        None,
        MiningRpcConfig {
            auth: false,
            ..cookie_port()
        },
    );
    // Longer than the wait below, so a count that never comes fails there and says so.
    config.run_for = Some(2 * WAIT);
    let peer_config = DevnetConfig {
        mining_rpc: None,
        ..config.clone()
    };
    let printed = Printed::default();
    let mut out = printed.clone();
    let process = tokio::spawn(async move { run(&config, &mut out).await.map(|_| ()) });
    let node_addr: SocketAddr = printed.wait_after("listening on ").await.parse().unwrap();
    let mining_addr: SocketAddr = printed
        .wait_after("mining calls on ")
        .await
        .parse()
        .unwrap();

    // This package's version, as Bitcoin Core numbers one: 10000 * major + 100 * minor + patch.
    let part = |digits: &str| digits.parse::<u32>().unwrap();
    let version = 10_000 * part(env!("CARGO_PKG_VERSION_MAJOR"))
        + 100 * part(env!("CARGO_PKG_VERSION_MINOR"))
        + part(env!("CARGO_PKG_VERSION_PATCH"));
    // Every connection of this node is one a peer opened.
    let answer_with = |num_connections: u32| {
        format!(
            r#"{{"error":null,"id":"1","result":{{"connections":{num_connections},"connections_in":{num_connections},"connections_out":0,"protocolversion":1,"subversion":"/starknet-pq-devnet:{}/","version":{version}}}}}"#,
            env!("CARGO_PKG_VERSION")
        )
    };
    // A node alone says it has no connection, which pool software refuses to mine on.
    assert_eq!(network_info_body(mining_addr).await, answer_with(0));

    // A second node connects to it: one connection, and nothing else in the answer changes.
    let peer = launch(&DevnetConfig {
        peers: vec![node_addr],
        ..peer_config
    })
    .await
    .unwrap();
    let started = Instant::now();
    loop {
        let answer_body = network_info_body(mining_addr).await;
        if answer_body == answer_with(1) {
            break;
        }
        assert!(
            started.elapsed() < WAIT,
            "the node never answered one connection; last answer: {answer_body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    peer.shutdown().await;
    // The stop of a node is the other test's to check.
    process.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_writes_its_cookie_and_serves_the_mining_port_to_who_presents_it() {
    let data_dir = TempDir::new().unwrap();
    let config = config(Some(data_dir.path().to_path_buf()), cookie_port());
    let printed = Printed::default();
    let mut out = printed.clone();
    let process = tokio::spawn(async move { run(&config, &mut out).await.map(|_| ()) });
    let mining_addr: SocketAddr = printed
        .wait_after("mining calls on ")
        .await
        .parse()
        .unwrap();
    let cookie_path = PathBuf::from(printed.wait_after("mining cookie in ").await);
    assert_eq!(cookie_path, data_dir.path().join(".cookie"));
    let cookie = std::fs::read(&cookie_path)
        .expect("the cookie file is read while the node runs, within its 4 seconds");
    assert!(cookie.starts_with(b"__cookie__:"), "{cookie:?}");

    // With the cookie the call reaches the method, which refuses it for its parameters.
    let (status_line, answer) = call(mining_addr, Some(&basic(&cookie))).await;
    assert_eq!(status_line, "HTTP/1.1 200 OK", "{answer}");
    assert!(answer.contains(r#""code":-1,"#), "{answer}");
    // This node produces no blocks, so it has no candidate to hand out.
    assert_eq!(
        client(mining_addr, &cookie)
            .create_aux_block(&reward_address(7))
            .await,
        Err(AuxRpcError::Syncing)
    );
    // `help`, as pool software asks which calls a node has: the answer names both.
    let help = r#"{"jsonrpc":"1.0","id":"1","method":"help","params":[]}"#;
    let (status_line, answer) = call_with(mining_addr, Some(&basic(&cookie)), help).await;
    assert_eq!(status_line, "HTTP/1.1 200 OK", "{answer}");
    let (_, answer_body) = answer.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        answer_body,
        r#"{"error":null,"id":"1","result":"== Control ==\nhelp ( \"command\" )\n\n== Mining ==\ncreateauxblock \"address\"\nsubmitauxblock \"hash\" \"auxpow\"\n\n== Network ==\ngetnetworkinfo"}"#
    );
    // It is behind the credential as the other calls are.
    let (status_line, answer) = call_with(mining_addr, None, help).await;
    assert_eq!(status_line, "HTTP/1.1 401 Unauthorized", "{answer}");
    // Without it, and with another password, the caller is refused.
    let (status_line, answer) = call(mining_addr, None).await;
    assert_eq!(status_line, "HTTP/1.1 401 Unauthorized", "{answer}");
    let (status_line, answer) = call(mining_addr, Some(&basic(b"__cookie__:guess"))).await;
    assert_eq!(status_line, "HTTP/1.1 401 Unauthorized", "{answer}");

    // The run ends at its deadline: the port closes and the cookie file is removed.
    process.await.unwrap().unwrap();
    assert!(TcpStream::connect(mining_addr).await.is_err());
    assert!(!cookie_path.exists());
}

#[tokio::test]
async fn a_node_with_nowhere_to_write_its_cookie_does_not_start() {
    // A configuration the command line refuses: authentication on, no credential, no cookie
    // path, and no data directory.
    let config = config(None, cookie_port());
    let mut out = Vec::new();
    let error = run(&config, &mut out).await.unwrap_err();
    assert!(
        matches!(&error, RunError::Io(io_error) if io_error.kind() == io::ErrorKind::InvalidInput),
        "{error}"
    );
    assert_eq!(out, b"");
}

#[tokio::test]
async fn a_taken_mining_address_fails_the_start_and_writes_no_cookie() {
    let data_dir = TempDir::new().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = config(
        Some(data_dir.path().to_path_buf()),
        MiningRpcConfig {
            listen: taken.local_addr().unwrap(),
            ..cookie_port()
        },
    );
    let mut out = Vec::new();
    let error = run(&config, &mut out).await.unwrap_err();
    assert!(
        matches!(&error, RunError::Io(io_error) if io_error.kind() == io::ErrorKind::AddrInUse),
        "{error}"
    );
    assert_eq!(out, b"");
    assert!(!data_dir.path().join(".cookie").exists());
}
