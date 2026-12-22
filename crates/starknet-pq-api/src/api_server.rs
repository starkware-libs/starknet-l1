//! The API's server: the methods behind the HTTP layer, on a listener the process bound.

use std::io;
use std::net::SocketAddr;

use jsonrpsee::core::middleware::RpcServiceBuilder;
use jsonrpsee::server::{BatchRequestConfig, Server, ServerConfig, ServerHandle};
use starknet_pq_net::service::NodeHandle;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::info;

use crate::http_layer::ApiHttpLayer;
use crate::network_info::NetworkInfo;
use crate::path_rules::PathRulesLayer;
use crate::rpc_methods::rpc_module;

/// What the server allows its clients. The defaults suit a node behind a load balancer; a
/// node open to the internet without one needs limits per client, which are not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiLimits {
    /// Connections served at once; one beyond them is answered 429.
    pub max_connections: u32,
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
            max_connections: 256,
            max_request_bytes: 1024 * 1024,
            max_response_bytes: 4 * 1024 * 1024,
            max_batch_calls: 50,
            max_signature_checks: 2,
        }
    }
}

/// A running API server. Dropping it stops the server.
pub struct ApiServer {
    local_addr: SocketAddr,
    server: ServerHandle,
}

impl ApiServer {
    /// The address the server listens on.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops the server and waits until its connections have closed.
    pub async fn stop(self) {
        // An error means it was stopped already.
        let _ = self.server.stop();
        self.server.stopped().await;
    }
}

/// Serves the API on `listener`: the methods on `node`, `spq_getNetwork` answering `network`,
/// within `limits`. Must be called on a tokio runtime, which the server runs on.
///
/// # Errors
///
/// The signature check limit is invalid or the server could not start.
pub fn serve(
    listener: TcpListener,
    node: NodeHandle,
    network: NetworkInfo,
    limits: ApiLimits,
) -> io::Result<ApiServer> {
    let local_addr = listener.local_addr()?;
    let methods = rpc_module(node.clone(), network, limits.max_signature_checks)?;
    let config = ServerConfig::builder()
        .http_only()
        .max_connections(limits.max_connections)
        .max_request_body_size(limits.max_request_bytes)
        .max_response_body_size(limits.max_response_bytes)
        .set_batch_request_config(BatchRequestConfig::Limit(limits.max_batch_calls))
        .build();
    let http_layer = ApiHttpLayer::new(node);
    let server = Server::builder()
        .set_config(config)
        .set_http_middleware(tower::ServiceBuilder::new().layer(http_layer))
        .set_rpc_middleware(RpcServiceBuilder::new().layer(PathRulesLayer))
        .build_from_tcp(listener.into_std()?)?;
    let server = server.start(methods);
    info!(target: "api", %local_addr, "API listening");
    Ok(ApiServer { local_addr, server })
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
