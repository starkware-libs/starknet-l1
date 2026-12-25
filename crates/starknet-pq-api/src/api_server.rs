//! The API's server: the methods behind the HTTP layer, on a listener the process bound.

use core::time::Duration;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use http::Request;
use hyper::body::Incoming;
use jsonrpsee::Methods;
use jsonrpsee::core::BoxError;
use jsonrpsee::core::middleware::RpcServiceBuilder;
use jsonrpsee::server::{
    BatchRequestConfig, HttpBody, HttpRequest, HttpResponse, Server, ServerConfig, StopHandle,
    serve_with_graceful_shutdown,
};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_p2p::upgrades::Upgrades;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tokio_util::io::InspectWriter;
use tower::{Service, ServiceExt, service_fn};
use tracing::info;

use crate::api_counters::{ApiCounters, ApiCounts};
use crate::body_deadline::BodyDeadlineLayer;
use crate::connection_server::ConnectionServer;
use crate::http_layer::ApiHttpLayer;
use crate::network_info::NetworkInfo;
use crate::path_rules::PathRulesLayer;
use crate::rpc_methods::rpc_module;

/// The time active calls share to finish when the server stops.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(30);

/// The number of simultaneous JSON-RPC requests, shared across all connections.
const DEFAULT_MAX_REQUESTS: u16 = 256;

/// The limits all clients share. A public API relies on its load balancer for per-client limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiLimits {
    /// Open sockets, including those between requests. The next connection closes without
    /// an HTTP response.
    pub max_open_connections: usize,
    /// How long a connection may go without a request in progress or output to the socket.
    /// Must be positive.
    /// The first request head also has jsonrpsee's 30-second deadline.
    pub idle_timeout: Duration,
    /// JSON-RPC requests in progress at once, each from its head to its answer; one beyond
    /// them is answered 429. An idle connection holds only its socket slot.
    pub max_connections: u32,
    /// How long a request's body has to arrive whole, counted from the end of its head. A
    /// request whose body takes longer is answered 408 and is no longer in progress.
    pub request_body_timeout: Duration,
    /// Maximum request bytes, counting the complete JSON-RPC envelope or batch.
    /// Each submitted transaction has its own limit after hex decoding.
    pub max_request_bytes: u32,
    /// The longest response body, in bytes.
    pub max_response_bytes: u32,
    /// The most calls in one batch.
    pub max_batch_calls: u32,
    /// Submitted signatures verified at once; a submission beyond them waits.
    pub max_signature_checks: usize,
}

impl Default for ApiLimits {
    fn default() -> Self {
        Self {
            // Budget for one socket per active HTTP/1.1 request and as many idle keep-alives.
            max_open_connections: 2 * usize::from(DEFAULT_MAX_REQUESTS),
            idle_timeout: Duration::from_secs(30),
            max_connections: u32::from(DEFAULT_MAX_REQUESTS),
            request_body_timeout: Duration::from_secs(15),
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
            max_batch_calls: 50,
            max_signature_checks: 2,
        }
    }
}

impl ApiLimits {
    /// The limits jsonrpsee enforces on HTTP requests. The listener limits open connections,
    /// [`BodyDeadlineLayer`] limits upload time and the methods limit signature checks.
    pub fn server_config(&self) -> ServerConfig {
        ServerConfig::builder()
            .http_only()
            .max_connections(self.max_connections)
            .max_request_body_size(self.max_request_bytes)
            .max_response_body_size(self.max_response_bytes)
            .set_batch_request_config(BatchRequestConfig::Limit(self.max_batch_calls))
            .build()
    }
}

/// A running API server. Dropping it stops the server.
pub struct ApiServer {
    local_addr: SocketAddr,
    server: ConnectionServer,
    counters: Arc<ApiCounters>,
}

impl ApiServer {
    /// The address the server listens on.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// What the server's methods were asked and answered so far.
    pub fn counts(&self) -> ApiCounts {
        self.counters.counts(Instant::now())
    }

    /// Stops accepting connections and gives active calls 30 seconds to finish.
    pub async fn stop(self) {
        self.server.stop().await;
    }
}

/// Serves the API on `listener`: the methods on `node`, `spq_getNetwork` answering `network`
/// and the rules of the next block under `upgrades`, the node's own, within `limits`. Must be
/// called on a tokio runtime, which the server runs on.
///
/// # Errors
///
/// The idle timeout is zero, a connection or signature check limit is invalid, or the
/// server could not start.
pub fn serve(
    listener: TcpListener,
    node: NodeHandle,
    network: NetworkInfo,
    upgrades: Upgrades,
    limits: ApiLimits,
) -> io::Result<ApiServer> {
    if limits.idle_timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "idle_timeout must be positive",
        ));
    }
    let slots = concurrency_limit("max_open_connections", limits.max_open_connections)?;
    // Register on the serving runtime. The runtime that bound the socket may stop first.
    let listener = TcpListener::from_std(listener.into_std()?)?;
    let local_addr = listener.local_addr()?;
    let counters = Arc::new(ApiCounters::default());
    let methods = Methods::from(rpc_module(
        node.clone(),
        network,
        upgrades,
        limits.max_signature_checks,
        Arc::clone(&counters),
    )?);
    // The HTTP layer is the outer one: it adds the CORS header to a late body's answer.
    let http_middleware = tower::ServiceBuilder::new()
        .layer(ApiHttpLayer::new(node))
        .layer(BodyDeadlineLayer::new(limits.request_body_timeout));
    // Clones of this builder share the request limit across all connections.
    let builder = Server::builder()
        .set_config(limits.server_config())
        .set_http_middleware(http_middleware)
        .set_rpc_middleware(RpcServiceBuilder::new().layer(PathRulesLayer))
        .to_service_builder();
    let server = ConnectionServer::start(
        listener,
        "wallet",
        slots,
        SHUTDOWN_GRACE_PERIOD,
        || {},
        move |stream, stop_handle| {
            let service = builder.clone().build(methods.clone(), stop_handle.clone());
            serve_connection(stream, service, stop_handle, limits.idle_timeout)
        },
    );
    info!(target: "api", %local_addr, "API listening");
    Ok(ApiServer {
        local_addr,
        server,
        counters,
    })
}

/// The jsonrpsee server detects HTTP/1.1 or HTTP/2 and times the first request head. Apply an idle
/// deadline across all paths as well, including after a health check.
async fn serve_connection<S>(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    service: S,
    stop_handle: StopHandle,
    idle_timeout: Duration,
) where
    S: Service<HttpRequest, Response = HttpResponse, Error = BoxError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    let (active_calls, changes) = watch::channel(0);
    // A method can finish long before the client has read a full block. Every successful
    // write restarts the idle timer even though the number of calls stays the same.
    let writes = active_calls.clone();
    let stream = InspectWriter::new(stream, move |_| writes.send_modify(|_| {}));
    let service = service_fn(move |request: Request<Incoming>| {
        let call = ActiveCall::start(active_calls.clone());
        let answer = service.clone().oneshot(request.map(HttpBody::new));
        async move {
            let _call = call;
            answer.await.map_err(io::Error::other)
        }
    });
    tokio::select! {
        _ = serve_with_graceful_shutdown(stream, service, stop_handle.shutdown()) => {}
        () = idle_for(changes, idle_timeout) => {}
    }
}

/// HTTP/2 can serve several requests on one connection. Only the last one to finish
/// restarts its idle timer, including when the client cancels a stream.
struct ActiveCall(watch::Sender<usize>);

impl ActiveCall {
    fn start(active_calls: watch::Sender<usize>) -> Self {
        active_calls.send_modify(|count| {
            *count = count.checked_add(1).expect("one count per live request");
        });
        Self(active_calls)
    }
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        self.0.send_modify(|count| {
            *count = count.checked_sub(1).expect("each request was counted once");
        });
    }
}

async fn idle_for(mut changes: watch::Receiver<usize>, idle_timeout: Duration) {
    while changes.wait_for(|count| *count == 0).await.is_ok() {
        if !matches!(timeout(idle_timeout, changes.changed()).await, Ok(Ok(()))) {
            return;
        }
    }
}

pub(crate) fn concurrency_limit(name: &str, limit: usize) -> io::Result<Semaphore> {
    if !(1..=Semaphore::MAX_PERMITS).contains(&limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be between 1 and {}", Semaphore::MAX_PERMITS),
        ));
    }
    Ok(Semaphore::new(limit))
}

#[cfg(test)]
#[path = "api_server_test.rs"]
mod api_server_test;
