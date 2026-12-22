use core::time::Duration;
use serde_json::json;
use starknet_pq_ledger_core::{Digest, Height};
use starknet_pq_pow::aux_pow::ChainId;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;
use crate::http_test_support::read_request;
use starknet_pq_pow::compact_target::{CompactTarget, FullTarget};

const HASH_HEX: &str = "02030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021";
const PREVIOUS_HASH_HEX: &str = "a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0";
const TARGET_HEX: &str = "0000000000000000000000000000000000000000000000000000ffff00000000";
/// `user:pass` in base64.
const AUTHORIZATION_OF_USER_PASS: &str = "Basic dXNlcjpwYXNz";

/// The request a stub server read: its request line, its headers with lowercase names, and
/// its body.
#[derive(Debug, PartialEq, Eq)]
struct ReceivedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl ReceivedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A stub of a producer's mining RPC: it accepts one connection, reads one request, writes
/// `response` as it is and closes. Returns the stub's address and the request it read.
async fn stub_server(response: Vec<u8>) -> (String, JoinHandle<ReceivedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_and_port = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { answer_one_request(&listener, &response).await });
    (host_and_port, server)
}

/// Accepts one connection on `listener`, reads one request, writes `response` as it is and
/// closes. Returns the request it read.
async fn answer_one_request(listener: &TcpListener, response: &[u8]) -> ReceivedRequest {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (head, body) = read_request(&mut stream)
        .await
        .expect("the client sent a complete request");
    // A client that stops reading an answer it refuses may close first.
    let _ = stream.write_all(response).await;
    let _ = stream.shutdown().await;

    let mut lines = head.lines().take_while(|line| !line.is_empty());
    let request_line = lines.next().unwrap().to_owned();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(": ").unwrap();
            (name.to_lowercase(), value.to_owned())
        })
        .collect();
    ReceivedRequest {
        request_line,
        headers,
        body,
    }
}

/// An HTTP response with `status_line` (`200 OK`) and `body`.
fn http_response(status_line: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn ok_response(body: &Value) -> Vec<u8> {
    http_response("200 OK", &body.to_string())
}

fn result_response(result: &Value) -> Vec<u8> {
    ok_response(&json!({"jsonrpc": "2.0", "id": 1, "result": result}))
}

fn client(host_and_port: &str) -> AuxRpcClient {
    AuxRpcClient::new(
        AuxRpcEndpoint::from_url(&format!("http://{host_and_port}")).unwrap(),
        Some(AuxRpcCredentials::from_user_and_password("user", "pass").unwrap()),
    )
}

fn reward_address() -> Address {
    Address::from([0xa4; 32])
}

fn block_hash() -> BlockHash {
    let mut hash_bytes: [u8; 32] =
        core::array::from_fn(|index| 0x02 + u8::try_from(index).unwrap());
    hash_bytes.reverse();
    BlockHash(Digest(hash_bytes))
}

fn aux_block_answer() -> Value {
    json!({
        "hash": HASH_HEX,
        "chainid": 0x5350,
        "previousblockhash": PREVIOUS_HASH_HEX,
        "coinbasevalue": 5_000_000_000u64,
        "bits": "1d00ffff",
        "height": 1_234_567,
        "target": TARGET_HEX,
    })
}

/// How long a test waits on a socket. An exchange with the stub takes milliseconds; a test
/// that waits this long fails and says what it waited for, where it would hang.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// What `exchange` gives, within [`SOCKET_TIMEOUT`].
async fn within_socket_timeout<T>(waited_for: &str, exchange: impl Future<Output = T>) -> T {
    tokio::time::timeout(SOCKET_TIMEOUT, exchange)
        .await
        .unwrap_or_else(|_| panic!("{waited_for} did not finish within {SOCKET_TIMEOUT:?}"))
}

/// The request the stub `server` read.
async fn request_read_by(server: JoinHandle<ReceivedRequest>) -> ReceivedRequest {
    within_socket_timeout("the stub server", server)
        .await
        .unwrap()
}

/// What `create_aux_block` returns when the stub answers with `response`.
async fn create_against(response: Vec<u8>) -> Result<AuxBlock, AuxRpcError> {
    let (host_and_port, server) = stub_server(response).await;
    let result = within_socket_timeout(
        "the call",
        client(&host_and_port).create_aux_block(&reward_address()),
    )
    .await;
    request_read_by(server).await;
    result
}

/// What `submit_aux_block` returns when the stub answers with `response`.
async fn submit_against(response: Vec<u8>) -> Result<bool, AuxRpcError> {
    let (host_and_port, server) = stub_server(response).await;
    let result = within_socket_timeout(
        "the call",
        client(&host_and_port).submit_aux_block(&block_hash(), &[0x01, 0xab, 0xff]),
    )
    .await;
    request_read_by(server).await;
    result
}

#[tokio::test]
async fn create_aux_block_sends_the_call_and_parses_the_answer() {
    let (host_and_port, server) = stub_server(result_response(&aux_block_answer())).await;
    let aux_block = within_socket_timeout(
        "the call",
        client(&host_and_port).create_aux_block(&reward_address()),
    )
    .await
    .unwrap();

    let mut previous_hash_bytes: [u8; 32] =
        core::array::from_fn(|index| 0xa1 + u8::try_from(index).unwrap());
    previous_hash_bytes.reverse();
    let mut full_target = [0u8; 32];
    full_target[4] = 0xff;
    full_target[5] = 0xff;
    assert_eq!(
        aux_block,
        AuxBlock {
            block_hash: block_hash(),
            chain_id: ChainId(0x5350),
            previous_block_hash: BlockHash(Digest(previous_hash_bytes)),
            coinbase_value: 5_000_000_000,
            bits: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
            height: Height(1_234_567),
            full_target: FullTarget::from_be_bytes(full_target),
        }
    );

    let request = request_read_by(server).await;
    assert_eq!(request.request_line, "POST / HTTP/1.1");
    assert_eq!(request.header("host"), Some(host_and_port.as_str()));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(
        request.header("authorization"),
        Some(AUTHORIZATION_OF_USER_PASS)
    );
    assert_eq!(
        request.body,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "createauxblock",
            "params": [format!("0x{}", "a4".repeat(32))],
        })
    );
}

#[tokio::test]
async fn submit_aux_block_sends_the_call_and_returns_the_producers_verdict() {
    for verdict in [true, false] {
        let (host_and_port, server) = stub_server(result_response(&json!(verdict))).await;
        let accepted = within_socket_timeout(
            "the call",
            client(&host_and_port).submit_aux_block(&block_hash(), &[0x01, 0xab, 0xff]),
        )
        .await;
        assert_eq!(accepted, Ok(verdict));

        let request = request_read_by(server).await;
        assert_eq!(request.request_line, "POST / HTTP/1.1");
        assert_eq!(
            request.header("authorization"),
            Some(AUTHORIZATION_OF_USER_PASS)
        );
        assert_eq!(
            request.body,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "submitauxblock",
                "params": [HASH_HEX, "01abff"],
            })
        );
    }
}

#[tokio::test]
async fn a_client_without_credentials_sends_no_authorization_and_the_urls_path_is_used() {
    let (host_and_port, server) = stub_server(result_response(&json!(true))).await;
    let endpoint = AuxRpcEndpoint::from_url(&format!("http://{host_and_port}/mining?x=1")).unwrap();
    let accepted = within_socket_timeout(
        "the call",
        AuxRpcClient::new(endpoint, None).submit_aux_block(&block_hash(), &[]),
    )
    .await;
    assert_eq!(accepted, Ok(true));
    let request = request_read_by(server).await;
    assert_eq!(request.request_line, "POST /mining?x=1 HTTP/1.1");
    assert_eq!(request.header("authorization"), None);
    assert_eq!(request.body["params"], json!([HASH_HEX, ""]));
}

/// A client given a cookie file sends nothing while the file is not there, and reads it again
/// for every call, as a producer writes a new cookie at every start.
#[tokio::test]
async fn a_client_reads_its_cookie_file_before_every_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        AuxRpcEndpoint::from_url(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let cookie_path = directory.path().join(".cookie");
    let client = AuxRpcClient::with_cookie_file(endpoint, cookie_path.clone());
    let block_hash = block_hash();
    // The stub answers two requests, one after the other: a request of the first call would
    // be the first it reads.
    let server = tokio::spawn(async move {
        let answer = result_response(&json!(true));
        let first = answer_one_request(&listener, &answer).await;
        let second = answer_one_request(&listener, &answer).await;
        [first, second]
    });

    let no_cookie = within_socket_timeout("the call", client.submit_aux_block(&block_hash, &[]));
    assert_eq!(
        no_cookie.await,
        Err(AuxRpcError::CookieFile(CookieFileError::Io(
            io::ErrorKind::NotFound
        )))
    );
    for password in ["one", "two"] {
        std::fs::write(&cookie_path, format!("__cookie__:{password}")).unwrap();
        let accepted =
            within_socket_timeout("the call", client.submit_aux_block(&block_hash, &[])).await;
        assert_eq!(accepted, Ok(true), "{password}");
    }

    let [first, second] = within_socket_timeout("the stub server", server)
        .await
        .unwrap();
    // `__cookie__:one` and `__cookie__:two` in base64.
    assert_eq!(
        first.header("authorization"),
        Some("Basic X19jb29raWVfXzpvbmU=")
    );
    assert_eq!(
        second.header("authorization"),
        Some("Basic X19jb29raWVfXzp0d28=")
    );
}

#[tokio::test]
async fn every_json_rpc_error_code_has_its_variant_whatever_the_http_status() {
    let codes = [
        (-5, AuxRpcError::InvalidAddress),
        (-8, AuxRpcError::BlockHashUnknown),
        (-10, AuxRpcError::Syncing),
        (-22, AuxRpcError::AuxPowDecodeFailed),
        (
            -32601,
            AuxRpcError::OtherRpcError {
                code: -32601,
                message: "the stub's message".to_owned(),
            },
        ),
    ];
    for (code, expected) in codes {
        let error = json!({"code": code, "message": "the stub's message"});
        // As a JSON-RPC 2.0 server answers, and as one in Bitcoin's tradition does.
        let as_json_rpc_2 = ok_response(&json!({"jsonrpc": "2.0", "id": 1, "error": error}));
        let as_bitcoin = http_response(
            "500 Internal Server Error",
            &json!({"result": null, "error": error, "id": 1}).to_string(),
        );
        assert_eq!(
            create_against(as_json_rpc_2.clone()).await,
            Err(expected.clone())
        );
        assert_eq!(submit_against(as_json_rpc_2).await, Err(expected.clone()));
        assert_eq!(submit_against(as_bitcoin).await, Err(expected));
    }
}

#[tokio::test]
async fn an_error_without_a_message_or_with_a_null_id_is_still_the_error() {
    let no_message = ok_response(&json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1}}));
    assert_eq!(
        submit_against(no_message).await,
        Err(AuxRpcError::OtherRpcError {
            code: -1,
            message: String::new(),
        })
    );
    let null_id = ok_response(&json!({"jsonrpc": "2.0", "id": null, "error": {"code": -10}}));
    assert_eq!(submit_against(null_id).await, Err(AuxRpcError::Syncing));
}

#[tokio::test]
async fn an_http_status_without_a_json_rpc_error_is_reported_as_the_status() {
    let responses = [
        (http_response("401 Unauthorized", ""), 401),
        (http_response("500 Internal Server Error", "not json"), 500),
        // A result under a failing status is not taken.
        (
            http_response(
                "503 Service Unavailable",
                &json!({"id": 1, "result": true}).to_string(),
            ),
            503,
        ),
        (
            http_response("404 Not Found", &"x".repeat(MAX_RESPONSE_BYTES + 1)),
            404,
        ),
    ];
    for (response, status) in responses {
        assert_eq!(
            submit_against(response).await,
            Err(AuxRpcError::HttpStatus(status))
        );
    }
}

#[tokio::test]
async fn an_answer_that_is_not_a_json_rpc_response_is_refused() {
    let whole = json!({"jsonrpc": "2.0", "id": 1, "result": true}).to_string();
    let not_responses = [
        // Cut short, with a content length that says so.
        whole[..whole.len() - 1].to_owned(),
        String::new(),
        "true".to_owned(),
        json!([{"id": 1, "result": true}]).to_string(),
        json!({"jsonrpc": "2.0", "id": 1}).to_string(),
        json!({"id": 1, "error": {"code": "-8", "message": "a string code"}}).to_string(),
        json!({"id": 1, "error": "an error that is no object"}).to_string(),
    ];
    for body in not_responses {
        assert_eq!(
            submit_against(http_response("200 OK", &body)).await,
            Err(AuxRpcError::MalformedAnswer(MalformedAnswer::NotAResponse)),
            "{body}"
        );
    }
}

#[tokio::test]
async fn an_answer_to_another_request_is_refused() {
    let wrong_ids = [
        json!({"id": 2, "result": true}),
        json!({"id": "1", "result": true}),
        json!({"id": null, "result": true}),
        json!({"result": true}),
        json!({"id": 2, "error": {"code": -8}}),
        // Only an explicit null stands for a request the server could not read.
        json!({"error": {"code": -8}}),
    ];
    for body in wrong_ids {
        assert_eq!(
            submit_against(ok_response(&body)).await,
            Err(AuxRpcError::MalformedAnswer(MalformedAnswer::WrongId)),
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_result_of_the_wrong_type_is_refused() {
    for not_a_bool in [
        json!("true"),
        json!(1),
        json!({}),
        json!([true]),
        json!(null),
    ] {
        assert_eq!(
            submit_against(result_response(&not_a_bool)).await,
            Err(AuxRpcError::MalformedAnswer(MalformedAnswer::NotABool))
        );
    }
    assert_eq!(
        create_against(result_response(&json!(true))).await,
        Err(AuxRpcError::MalformedAnswer(MalformedAnswer::AuxBlock(
            AuxBlockError::NotAnObject
        )))
    );
    let mut wrongly_typed = aux_block_answer();
    wrongly_typed["height"] = json!("1234567");
    assert_eq!(
        create_against(result_response(&wrongly_typed)).await,
        Err(AuxRpcError::MalformedAnswer(MalformedAnswer::AuxBlock(
            AuxBlockError::InvalidField { name: "height" }
        )))
    );
}

#[tokio::test]
async fn the_longest_answer_is_read_and_one_byte_more_is_refused() {
    let whole = json!({"jsonrpc": "2.0", "id": 1, "result": true}).to_string();
    // JSON may end in whitespace, so padding keeps the answer valid.
    let longest = format!("{whole:<MAX_RESPONSE_BYTES$}");
    assert_eq!(longest.len(), 16_384);
    assert_eq!(
        submit_against(http_response("200 OK", &longest)).await,
        Ok(true)
    );

    let too_long = format!("{longest} ");
    assert_eq!(
        submit_against(http_response("200 OK", &too_long)).await,
        Err(AuxRpcError::MalformedAnswer(MalformedAnswer::TooLarge))
    );
}

#[tokio::test]
async fn the_longest_head_is_read_and_a_longer_one_fails_the_exchange() {
    let body = json!({"jsonrpc": "2.0", "id": 1, "result": true}).to_string();
    let response_with_head_of = |num_head_bytes: usize| {
        let head_without_padding = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nx-padding: \r\n\r\n",
            body.len()
        );
        let padding = "p".repeat(num_head_bytes - head_without_padding.len());
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nx-padding: {padding}\r\n\r\n",
            body.len()
        );
        assert_eq!(head.len(), num_head_bytes);
        format!("{head}{body}").into_bytes()
    };
    assert_eq!(
        submit_against(response_with_head_of(MAX_RESPONSE_BYTES)).await,
        Ok(true)
    );
    // The description is the HTTP library's, so only the kind is pinned.
    assert!(matches!(
        submit_against(response_with_head_of(MAX_RESPONSE_BYTES + 1)).await,
        Err(AuxRpcError::Transport(TransportFailure::Exchange(_)))
    ));
}

#[tokio::test]
async fn an_exchange_that_breaks_off_is_a_transport_failure() {
    let whole = json!({"jsonrpc": "2.0", "id": 1, "result": true}).to_string();
    let cut_in_the_body = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
        whole.len(),
        &whole[..10]
    );
    let broken_responses = [
        cut_in_the_body.into_bytes(),
        b"HTTP/1.1 200 OK\r\ncontent-le".to_vec(),
        // Closed without a byte.
        Vec::new(),
        b"this is not HTTP\r\n\r\n".to_vec(),
    ];
    for response in broken_responses {
        // The description is the HTTP library's, so only the kind is pinned.
        assert!(matches!(
            submit_against(response).await,
            Err(AuxRpcError::Transport(TransportFailure::Exchange(_)))
        ));
    }
}

#[tokio::test]
async fn a_producer_that_does_not_listen_is_a_transport_failure() {
    // A port that was just free: the listener that held it is dropped.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_and_port = listener.local_addr().unwrap().to_string();
    drop(listener);
    assert_eq!(
        within_socket_timeout(
            "the call",
            client(&host_and_port).create_aux_block(&reward_address())
        )
        .await,
        Err(AuxRpcError::Transport(TransportFailure::Connect(
            io::ErrorKind::ConnectionRefused
        )))
    );
}
