//! The HTTP service that answers the mining port's calls (design §6.8), behind
//! [`crate::mining_http_layer`], which admits the caller. It reads one call from a request's
//! body ([`crate::mining_call`]), hands it to the port's [`MiningCalls`] and writes the
//! answer.
//!
//! It bounds what callers cost: a body longer than the limit is answered 413 before it is
//! read whole, one that has not arrived whole within the time limit closes its connection
//! unanswered.

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::sync::Arc;

use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use jsonrpsee::core::BoxError;
use jsonrpsee::server::{HttpBody, HttpRequest, HttpResponse};
use serde_json::Value;
use tower::Service;

use crate::mining_call::{CallError, METHOD_NOT_FOUND, answer, read_call};
use crate::mining_counters::{MiningCounters, RequestRefusal};

/// The future of a call's outcome.
pub type CallFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send + 'a>>;

/// What answers the calls of a mining port.
pub trait MiningCalls: Send + Sync + 'static {
    /// The result of the call of `method` with the positional `params`, or its error.
    fn call<'a>(&'a self, method: &'a str, params: Vec<Value>) -> CallFuture<'a>;
}

/// The error of a method the port does not serve, in Bitcoin Core's words.
pub fn method_not_found() -> CallError {
    CallError::new(METHOD_NOT_FOUND, "Method not found")
}

/// Reads a mining call and returns its HTTP response.
#[derive(Clone)]
pub(crate) struct MiningCallService {
    pub(crate) calls: Arc<dyn MiningCalls>,
    pub(crate) max_request_bytes: usize,
    pub(crate) request_timeout: Duration,
    pub(crate) counters: Arc<MiningCounters>,
}

impl Service<HttpRequest> for MiningCallService {
    type Response = HttpResponse;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, BoxError>> + Send + 'static>>;

    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: HttpRequest) -> Self::Future {
        let Self {
            calls,
            max_request_bytes,
            request_timeout,
            counters,
        } = self.clone();
        Box::pin(async move {
            let body = Limited::new(request.into_body(), max_request_bytes).collect();
            let Ok(body) = tokio::time::timeout(request_timeout, body).await else {
                // An error closes the connection without an answer, as the server does
                // for a head that takes as long.
                counters.count_refusal(RequestRefusal::TimedOut);
                return Err(BoxError::from("the request's body did not arrive in time"));
            };
            let body = match body {
                Ok(body) => body.to_bytes(),
                Err(error) if error.is::<LengthLimitError>() => {
                    counters.count_refusal(RequestRefusal::TooLarge);
                    return Ok(response(StatusCode::PAYLOAD_TOO_LARGE, Vec::new()));
                }
                // The caller stopped sending, or sent what is not HTTP.
                Err(_) => {
                    counters.count_refusal(RequestRefusal::Malformed);
                    return Ok(response(StatusCode::BAD_REQUEST, Vec::new()));
                }
            };
            let (id, is_json_rpc_2, outcome) = match read_call(&body) {
                Ok(call) => (
                    call.id,
                    call.is_json_rpc_2,
                    calls.call(&call.method, call.params).await,
                ),
                Err(not_a_call) => {
                    counters.count_refusal(RequestRefusal::Malformed);
                    (
                        not_a_call.id,
                        // A request that is no call is answered as a legacy one.
                        false,
                        Err(not_a_call.error),
                    )
                }
            };
            let (status, body) = answer(id, is_json_rpc_2, outcome);
            let status = StatusCode::from_u16(status)
                .expect("an answer's status is one of 200, 400, 404 and 500");
            Ok(response(status, body))
        })
    }
}

fn response(status: StatusCode, body: Vec<u8>) -> HttpResponse {
    let is_empty = body.is_empty();
    let mut response = HttpResponse::new(HttpBody::new(Full::from(body)));
    *response.status_mut() = status;
    if !is_empty {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    response
}

#[cfg(test)]
#[path = "mining_call_service_test.rs"]
mod mining_call_service_test;
