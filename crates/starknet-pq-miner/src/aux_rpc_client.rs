//! The client of the two calls a producer serves a miner: `createauxblock` for work and
//! `submitauxblock` for the proof of it, as JSON-RPC 2.0 over HTTP with basic authentication.
//!
//! Every call opens a connection of its own, sends one request and reads one answer of at most
//! [`MAX_RESPONSE_BYTES`]. No call has a deadline of its own: the caller bounds the time it
//! waits, and dropping a call abandons it. A client given a cookie file reads it before every
//! call (`aux_rpc_cookie_file`).

use core::fmt;
use std::io;
use std::path::PathBuf;

use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use starknet_pq_pow::mining_error_codes::{
    INVALID_ADDRESS, NO_WORK, UNDECODABLE_PROOF, UNKNOWN_BLOCK,
};
use starknet_pq_primitives::{Address, BlockHash, push_lower_hex};
use tokio::net::TcpStream;

use crate::aux_block::{AuxBlock, AuxBlockError, block_hash_to_get_hex};
use crate::aux_rpc_cookie_file::{CookieFileError, read_cookie_file};
use crate::aux_rpc_credentials::AuxRpcCredentials;
use crate::aux_rpc_endpoint::AuxRpcEndpoint;

/// The most bytes of an answer's body the client reads, and the most of its status line and
/// headers. An answer to `createauxblock` is a
/// few hundred bytes.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024;

/// The `id` of every request. A connection carries one request, so one value is enough to
/// tell that an answer is this request's.
const REQUEST_ID: u64 = 1;

/// How the exchange with the producer failed before an answer was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportFailure {
    /// No connection: the kind of the I/O error.
    Connect(io::ErrorKind),
    /// The connection failed, closed or spoke no HTTP, while the request was sent or the
    /// answer read: the HTTP library's description.
    Exchange(String),
}

/// How an answer that arrived whole is not an answer to the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MalformedAnswer {
    /// Its body is longer than [`MAX_RESPONSE_BYTES`].
    TooLarge,
    /// Its body is not a JSON-RPC response: not JSON, not an object, neither a result nor an
    /// error, or an error without an integer code.
    NotAResponse,
    /// It answers a request with another `id`.
    WrongId,
    /// The result of `createauxblock` is not an [`AuxBlock`].
    AuxBlock(AuxBlockError),
    /// The result of `submitauxblock` is not `true` or `false`.
    NotABool,
}

/// Why a call has no result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuxRpcError {
    /// The client's cookie file gave no credentials, so no request was sent.
    CookieFile(CookieFileError),
    /// No answer was read.
    Transport(TransportFailure),
    /// The producer answered with this HTTP status and no JSON-RPC error; 401 when it refuses
    /// the credentials.
    HttpStatus(u16),
    /// The producer's answer is not one to this call.
    MalformedAnswer(MalformedAnswer),
    /// JSON-RPC error -5: the address is invalid.
    InvalidAddress,
    /// JSON-RPC error -8: the producer knows no candidate of this block hash, or the hash is
    /// malformed.
    BlockHashUnknown,
    /// JSON-RPC error -10: the producer is syncing and hands out no work.
    Syncing,
    /// JSON-RPC error -22: the producer could not decode the proof.
    AuxPowDecodeFailed,
    /// Another JSON-RPC error.
    OtherRpcError { code: i64, message: String },
}

impl fmt::Display for AuxRpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

impl std::error::Error for AuxRpcError {}

/// What a client authenticates with.
enum Authentication {
    /// Nothing: the producer's authentication is turned off.
    None,
    Credentials(AuxRpcCredentials),
    /// The credentials in this cookie file, read before every call.
    CookieFile(PathBuf),
}

/// The client of one producer's mining RPC (see the module documentation).
pub struct AuxRpcClient {
    endpoint: AuxRpcEndpoint,
    authentication: Authentication,
}

impl AuxRpcClient {
    /// A client of the producer at `endpoint`, which authenticates with `credentials`; `None`
    /// sends no `Authorization` header.
    pub fn new(endpoint: AuxRpcEndpoint, credentials: Option<AuxRpcCredentials>) -> Self {
        Self {
            endpoint,
            authentication: match credentials {
                Some(credentials) => Authentication::Credentials(credentials),
                None => Authentication::None,
            },
        }
    }

    /// A client of the producer at `endpoint`, which authenticates with the credentials in
    /// `cookie_file`, read again before every call: the file need not exist yet, and a new
    /// cookie the producer writes when it restarts is taken up at the next call.
    pub const fn with_cookie_file(endpoint: AuxRpcEndpoint, cookie_file: PathBuf) -> Self {
        Self {
            endpoint,
            authentication: Authentication::CookieFile(cookie_file),
        }
    }

    /// Calls `createauxblock(address)`: asks for a block candidate that pays its reward to
    /// `reward_address`.
    ///
    /// # Errors
    ///
    /// See [`AuxRpcError`].
    pub async fn create_aux_block(
        &self,
        reward_address: &Address,
    ) -> Result<AuxBlock, AuxRpcError> {
        let result = self
            .call("createauxblock", json!([format!("0x{reward_address}")]))
            .await?;
        AuxBlock::from_json(&result)
            .map_err(|error| AuxRpcError::MalformedAnswer(MalformedAnswer::AuxBlock(error)))
    }

    /// Calls `submitauxblock(hash, auxpow)`: hands in `aux_pow_bytes`, a proof in Namecoin's
    /// `CAuxPow` serialization, for the candidate `block_hash`. `true` when the producer
    /// accepted the proof, `false` when it rejected it.
    ///
    /// # Errors
    ///
    /// See [`AuxRpcError`].
    pub async fn submit_aux_block(
        &self,
        block_hash: &BlockHash,
        aux_pow_bytes: &[u8],
    ) -> Result<bool, AuxRpcError> {
        let mut aux_pow_hex = String::new();
        push_lower_hex(aux_pow_bytes, &mut aux_pow_hex);
        let params = json!([block_hash_to_get_hex(block_hash), aux_pow_hex]);
        self.call("submitauxblock", params)
            .await?
            .as_bool()
            .ok_or(AuxRpcError::MalformedAnswer(MalformedAnswer::NotABool))
    }

    /// Calls `method` with `params` and returns the result of the answer.
    async fn call(&self, method: &str, params: Value) -> Result<Value, AuxRpcError> {
        let authorization = self.authorization().map_err(AuxRpcError::CookieFile)?;
        let request_body =
            json!({"jsonrpc": "2.0", "id": REQUEST_ID, "method": method, "params": params});
        let (status, body) = self
            .exchange(request_body.to_string(), authorization)
            .await
            .map_err(AuxRpcError::Transport)?;
        // A JSON-RPC error counts whatever the HTTP status: servers in Bitcoin's tradition
        // send it with status 404 or 500.
        match body.map(|body| parse_response(&body)) {
            Some(Ok(Err(rpc_error))) => Err(rpc_error),
            _ if !status.is_success() => Err(AuxRpcError::HttpStatus(status.as_u16())),
            Some(Ok(Ok(result))) => Ok(result),
            Some(Err(malformed)) => Err(AuxRpcError::MalformedAnswer(malformed)),
            None => Err(AuxRpcError::MalformedAnswer(MalformedAnswer::TooLarge)),
        }
    }

    /// The `Authorization` header of the next request; `None` to send none. A cookie file is
    /// read here, in the task: a read of at most a kilobyte of a local file is shorter than
    /// the connection the call opens next.
    fn authorization(&self) -> Result<Option<HeaderValue>, CookieFileError> {
        Ok(match &self.authentication {
            Authentication::None => None,
            Authentication::Credentials(credentials) => Some(credentials.header_value()),
            Authentication::CookieFile(path) => Some(read_cookie_file(path)?.header_value()),
        })
    }

    /// Sends `request_body` with `authorization`, if any, and reads the answer: its status and
    /// its body, or `None` for a body longer than [`MAX_RESPONSE_BYTES`], which is not read to
    /// its end.
    async fn exchange(
        &self,
        request_body: String,
        authorization: Option<HeaderValue>,
    ) -> Result<(StatusCode, Option<Bytes>), TransportFailure> {
        let exchange_failure = |error: hyper::Error| TransportFailure::Exchange(error.to_string());
        let stream = TcpStream::connect(self.endpoint.host_and_port())
            .await
            .map_err(|error| TransportFailure::Connect(error.kind()))?;
        // The status line and the headers of an answer are read into a buffer of at most
        // `MAX_RESPONSE_BYTES` as well; a longer head fails the exchange.
        let (mut request_sender, connection) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(MAX_RESPONSE_BYTES)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(exchange_failure)?;
        // The connection is driven beside the request. It ends when the sender is dropped,
        // at the end of this call, and what it fails with reaches the request below.
        let connection_task = tokio::spawn(connection);

        let mut request = Request::builder()
            .method(Method::POST)
            .uri(self.endpoint.path())
            .header(HOST, self.endpoint.host_and_port())
            .header(CONTENT_TYPE, "application/json");
        if let Some(authorization) = authorization {
            request = request.header(AUTHORIZATION, authorization);
        }
        let request = request
            .body(Full::new(Bytes::from(request_body)))
            .expect("the endpoint's path and host were parsed from a URL");
        let response = request_sender
            .send_request(request)
            .await
            .map_err(exchange_failure)?;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await;
        connection_task.abort();
        match body {
            Ok(body) => Ok((status, Some(body.to_bytes()))),
            Err(error) if error.is::<LengthLimitError>() => Ok((status, None)),
            Err(error) => Err(TransportFailure::Exchange(error.to_string())),
        }
    }
}

/// The result of the JSON-RPC response `body`, or the error it carries.
fn parse_response(body: &[u8]) -> Result<Result<Value, AuxRpcError>, MalformedAnswer> {
    let response: Value =
        serde_json::from_slice(body).map_err(|_| MalformedAnswer::NotAResponse)?;
    let response = response.as_object().ok_or(MalformedAnswer::NotAResponse)?;
    // A response has an error or a result; a JSON-RPC 1.0 server sends the other as null.
    let rpc_error = response.get("error").filter(|error| !error.is_null());
    let result = match (rpc_error, response.get("result")) {
        (Some(rpc_error), _) => {
            let code = rpc_error
                .get("code")
                .and_then(Value::as_i64)
                .ok_or(MalformedAnswer::NotAResponse)?;
            // Read for a person; an error without a message has none to show.
            let message = rpc_error.get("message").and_then(Value::as_str);
            Err(match i32::try_from(code) {
                Ok(INVALID_ADDRESS) => AuxRpcError::InvalidAddress,
                Ok(UNKNOWN_BLOCK) => AuxRpcError::BlockHashUnknown,
                Ok(NO_WORK) => AuxRpcError::Syncing,
                Ok(UNDECODABLE_PROOF) => AuxRpcError::AuxPowDecodeFailed,
                _ => AuxRpcError::OtherRpcError {
                    code,
                    message: message.unwrap_or_default().to_owned(),
                },
            })
        }
        (None, Some(result)) => Ok(result.clone()),
        (None, None) => return Err(MalformedAnswer::NotAResponse),
    };
    // An error to a request the server could not read has a null id; any other answer
    // names the request.
    let is_answer_to_request = match response.get("id") {
        Some(Value::Null) => result.is_err(),
        id => id.and_then(Value::as_u64) == Some(REQUEST_ID),
    };
    if !is_answer_to_request {
        return Err(MalformedAnswer::WrongId);
    }
    Ok(result)
}

#[cfg(test)]
#[path = "aux_rpc_client_test.rs"]
mod aux_rpc_client_test;
