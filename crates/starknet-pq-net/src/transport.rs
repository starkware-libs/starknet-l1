//! Each peer uses one TCP connection. The dialer identifies its network in a [`Preamble`].
//! The acceptor enforces a timeout. Messages arrive in queue order (see [`crate::framing`]).
//! Linux also limits unsent socket data to reduce delays on slow links.
//!
//! The protocol handshake follows [`SessionAuthenticator`]. The only current implementation,
//! [`NoSessionAuth`], provides no authentication.

use core::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use starknet_pq_p2p::peer::Direction;
use starknet_pq_p2p::units::NetworkId;
use tokio::net::{TcpListener, TcpStream};
use tracing::warn;

use crate::framing::{FrameError, Preamble, read_preamble, write_preamble};

/// How much data the kernel may hold unsent on a connection, in bytes. It is the delay a
/// message can find in the kernel's queue ahead of it, beyond the service's send queue:
/// 16 KiB take 1.3 ms at 100 Mbit/s. It does not limit the data in flight, so it costs no
/// throughput on a long path.
pub const SEND_QUEUE_LOW_WATER: u32 = 16 << 10;

/// A peer's connection.
#[derive(Debug)]
pub struct PeerLink {
    pub stream: TcpStream,
    /// The remote address: the dialed address for an outbound peer, the ephemeral source port
    /// for an inbound one.
    pub addr: SocketAddr,
    pub direction: Direction,
}

/// Why a peer could not be dialed or accepted.
#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Timeout,
    Frame(FrameError),
    /// The preamble named another network.
    OtherNetwork(NetworkId),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "i/o: {error}"),
            Self::Timeout => write!(formatter, "timed out"),
            Self::Frame(error) => write!(formatter, "{error}"),
            Self::OtherNetwork(network) => write!(formatter, "network {}", network.0),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<FrameError> for TransportError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

/// Authenticates a peer on its connection, before the protocol handshake.
pub trait SessionAuthenticator: Send + Sync + 'static {
    /// Runs the authentication exchange; an error drops the peer.
    fn authenticate<'a>(
        &'a self,
        stream: &'a mut TcpStream,
        direction: Direction,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;
}

/// No session authentication: peers are whoever holds the connection. For development
/// networks until the post-quantum session authentication (design §1.2) is decided.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSessionAuth;

impl SessionAuthenticator for NoSessionAuth {
    fn authenticate<'a>(
        &'a self,
        _stream: &'a mut TcpStream,
        _direction: Direction,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

/// Opens the connection to `addr` and sends the preamble, within `timeout` in all.
pub async fn dial(
    addr: SocketAddr,
    network: NetworkId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    dial_with(TcpStream::connect(addr), addr, network, timeout).await
}

async fn dial_with(
    connection: impl Future<Output = io::Result<TcpStream>>,
    addr: SocketAddr,
    network: NetworkId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    let connect = async {
        let mut stream = connection.await?;
        tune(&stream)?;
        write_preamble(&mut stream, &Preamble { network }).await?;
        Ok::<PeerLink, TransportError>(PeerLink {
            stream,
            addr,
            direction: Direction::Outbound,
        })
    };
    tokio::time::timeout(timeout, connect)
        .await
        .map_err(|_| TransportError::Timeout)?
}

/// The next connection `listener` accepts. An error from the listener (out of file
/// descriptors, say) is logged and retried after a pause, so it does not spin.
pub async fn accept_stream(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(accepted) => return accepted,
            Err(error) => {
                warn!(target: "net::transport", %error, "accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Reads the preamble of an accepted connection, within `timeout`: the connection of a peer on
/// `network`, or an error if it names another network, is not ours, or is silent. The caller
/// has already decided that the address may connect.
pub async fn accept_peer(
    mut stream: TcpStream,
    addr: SocketAddr,
    network: NetworkId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    let preamble = tokio::time::timeout(timeout, read_preamble(&mut stream))
        .await
        .map_err(|_| TransportError::Timeout)??;
    if preamble.network != network {
        return Err(TransportError::OtherNetwork(preamble.network));
    }
    tune(&stream)?;
    Ok(PeerLink {
        stream,
        addr,
        direction: Direction::Inbound,
    })
}

/// Sets the socket options of a peer connection: no Nagle delay, and a limit on the unsent data
/// the kernel holds ([`SEND_QUEUE_LOW_WATER`]; Linux only, elsewhere a message can wait behind
/// more data than the service's send queue holds).
fn tune(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    #[cfg(target_os = "linux")]
    socket2::SockRef::from(stream).set_tcp_notsent_lowat(SEND_QUEUE_LOW_WATER)?;
    Ok(())
}

#[cfg(test)]
#[path = "transport_test.rs"]
mod transport_test;
