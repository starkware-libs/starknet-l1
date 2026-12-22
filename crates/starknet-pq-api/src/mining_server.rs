//! The server of the mining calls (design §6.8): a port of its own, apart from the API's,
//! behind [`crate::mining_http_layer`], which admits a caller, and
//! [`crate::mining_call_service`], which answers its call. It accepts the connections
//! itself and serves each as HTTP/1.1, so that it can close one whose request does not
//! arrive: jsonrpsee, which serves the API, limits that time for the first request of a
//! connection alone, and for no request's body.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use http::Request;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use jsonrpsee::server::HttpBody;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};
use tower::{Layer, Service};
use tracing::{info, warn};

use crate::api_server::concurrency_limit;
use crate::mining_call_service::{MiningCallService, MiningCalls};
use crate::mining_counters::{MiningCounters, RequestRefusal};
use crate::mining_credential::MiningAuth;
use crate::mining_http_layer::MiningHttpLayer;

/// How long a caller has to send a request's head, and then as long again for its body: 30
/// seconds, the default of Bitcoin Core's `-rpcservertimeout`.
pub const MINING_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the port waits before it accepts again after an accept failed, as when the
/// process is out of file descriptors.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// What the mining port allows its callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MiningLimits {
    /// Connections served at once. Excess connections close without an HTTP response.
    pub max_connections: usize,
    /// The longest request body, in bytes; a longer one is answered 413.
    pub max_request_bytes: usize,
    /// How long a caller has to send a request's head, counted from when the connection
    /// opens or the answer before it is written, and then as long again for its body. A
    /// connection whose head or body takes longer is closed without an answer, so one that
    /// is open and sends nothing is closed after this long too.
    pub request_timeout: Duration,
}

impl Default for MiningLimits {
    fn default() -> Self {
        Self {
            max_connections: 256,
            max_request_bytes: 256 * 1024,
            request_timeout: MINING_REQUEST_TIMEOUT,
        }
    }
}

/// A running server of the mining calls. Dropping it stops the server.
pub struct MiningServer {
    local_addr: SocketAddr,
    stop: watch::Sender<()>,
    accept_loop: JoinHandle<()>,
}

impl MiningServer {
    /// The address the server listens on.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops accepting connections and gives all active calls one shared request timeout to finish.
    pub async fn stop(self) {
        drop(self.stop);
        // An error means the loop panicked, which it has no way to; it is stopped.
        let _ = self.accept_loop.await;
    }
}

/// Serves the mining calls on `listener` to the callers `auth` admits, answered by `calls`,
/// within `limits`, and counts in `counters` the requests it refuses before it reads a
/// method. Must be called on a tokio runtime, which the server runs on.
///
/// # Errors
///
/// The connection limit is invalid or the listener has no local address.
pub fn serve_mining(
    listener: TcpListener,
    auth: MiningAuth,
    calls: Arc<dyn MiningCalls>,
    limits: MiningLimits,
    counters: Arc<MiningCounters>,
) -> io::Result<MiningServer> {
    let slots = Arc::new(concurrency_limit(
        "max_connections",
        limits.max_connections,
    )?);
    let local_addr = listener.local_addr()?;
    if matches!(auth, MiningAuth::Off) {
        warn!(target: "api", %local_addr, "the mining calls are served without authentication");
    }
    let layers = PortLayers {
        http: MiningHttpLayer::new(auth, Arc::clone(&counters)),
        call: MiningCallService {
            calls,
            max_request_bytes: limits.max_request_bytes,
            request_timeout: limits.request_timeout,
            counters,
        },
    };
    let (stop, stopped) = watch::channel(());
    let accept_loop = tokio::spawn(accept_connections(listener, layers, slots, stopped));
    info!(target: "api", %local_addr, "mining calls listening");
    Ok(MiningServer {
        local_addr,
        stop,
        accept_loop,
    })
}

/// What every connection of a port is served with.
#[derive(Clone)]
struct PortLayers {
    http: MiningHttpLayer,
    call: MiningCallService,
}

/// Accepts connections until shutdown. All connections share one request timeout
/// to finish before the server closes any that remain.
async fn accept_connections(
    listener: TcpListener,
    layers: PortLayers,
    slots: Arc<Semaphore>,
    mut stopped: watch::Receiver<()>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            Some(_) = connections.join_next() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                        layers.call.counters.count_refusal(RequestRefusal::OverCapacity);
                        continue;
                    };
                    let connection = serve_connection(stream, layers.clone(), stopped.clone());
                    connections.spawn(async move {
                        let _slot = slot;
                        connection.await;
                    });
                }
                Err(error) => {
                    warn!(target: "api", %error, "the mining port could not accept a connection");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            },
        }
    }
    drop(listener);
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(layers.call.request_timeout, drain)
        .await
        .is_err()
    {
        connections.shutdown().await;
    }
}

/// Serves one connection and stops accepting new requests on shutdown.
async fn serve_connection(stream: TcpStream, layers: PortLayers, mut stopped: watch::Receiver<()>) {
    // A small answer is sent when it is written, as jsonrpsee sends the API's. A socket
    // that refuses the option still serves.
    let _ = stream.set_nodelay(true);
    let service = layers.http.layer(layers.call.clone());
    let has_had_a_request = Arc::new(AtomicBool::new(false));
    let service = service_fn({
        let has_had_a_request = Arc::clone(&has_had_a_request);
        move |request: Request<Incoming>| {
            has_had_a_request.store(true, Ordering::Relaxed);
            let mut service = service.clone();
            let answered = service.call(request.map(HttpBody::new));
            // The error of a body that did not arrive in time, which closes the connection.
            async move { answered.await.map_err(io::Error::other) }
        }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(layers.call.request_timeout)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    // An error is the caller's: it closed the connection, sent what is not HTTP, or ran
    // out of time. Either way the connection is closed.
    let served = tokio::select! {
        served = connection.as_mut() => served,
        _ = stopped.changed() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    // The time of a head ran out. On a connection that has had a request it is the wait
    // for a next one that ended, which refuses nothing.
    match served {
        Err(error) if error.is_timeout() && !has_had_a_request.load(Ordering::Relaxed) => {
            layers.call.counters.count_refusal(RequestRefusal::TimedOut);
        }
        // What the caller sent is not an HTTP request: no service saw it.
        Err(error) if error.is_parse() => {
            layers
                .call
                .counters
                .count_refusal(RequestRefusal::Malformed);
        }
        _ => {}
    }
}
