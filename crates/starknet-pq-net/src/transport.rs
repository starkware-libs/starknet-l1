//! Each peer uses one TCP connection. The dialer identifies its network in a [`Preamble`].
//! The two then exchange keys, and everything after that is encrypted (see
//! [`crate::encrypted_stream`]). The acceptor enforces a timeout over both steps. Messages arrive
//! in queue order (see [`crate::framing`]).
//! Linux also limits unsent socket data to reduce delays on slow links.
//!
//! The protocol handshake follows the key exchange. Nothing authenticates the session, since
//! a node has no identity (design §1.2): a peer is whoever holds the connection.

use core::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_p2p::peer::Direction;
use starknet_pq_p2p::units::ChainId;
use tokio::net::{TcpListener, TcpStream};
use tracing::warn;

use crate::encrypted_stream::{EncryptedStream, SessionValue, encrypt_accepted, encrypt_dialed};
use crate::framing::{FrameError, Preamble, read_preamble, write_preamble};

/// How much data the kernel may hold unsent on a connection, in bytes. It is the delay a
/// message can find in the kernel's queue ahead of it, beyond the service's send queue:
/// 16 KiB take 1.3 ms at 100 Mbit/s. It does not limit the data in flight, so it costs no
/// throughput on a long path.
pub const SEND_QUEUE_LOW_WATER: u32 = 16 << 10;

/// A peer's connection.
#[derive(Debug)]
pub struct PeerLink {
    pub stream: EncryptedStream,
    pub session_value: SessionValue,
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
    OtherNetwork(ChainId),
    /// The key exchange failed, or the peer does not offer the protocol's.
    KeyExchange(io::Error),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "i/o: {error}"),
            Self::Timeout => write!(formatter, "timed out"),
            Self::Frame(error) => write!(formatter, "{error}"),
            Self::OtherNetwork(chain_id) => write!(formatter, "chain {chain_id}"),
            Self::KeyExchange(error) => write!(formatter, "key exchange: {error}"),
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

/// Opens the connection to `addr`, sends the preamble and exchanges keys, within `timeout` in all.
pub async fn dial(
    addr: SocketAddr,
    chain_id: ChainId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    dial_with(TcpStream::connect(addr), addr, chain_id, timeout).await
}

async fn dial_with(
    connection: impl Future<Output = io::Result<TcpStream>>,
    addr: SocketAddr,
    chain_id: ChainId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    let connect = async {
        let mut stream = connection.await?;
        tune(&stream)?;
        write_preamble(&mut stream, &Preamble { chain_id }).await?;
        let stream = encrypt_dialed(stream, addr)
            .await
            .map_err(TransportError::KeyExchange)?;
        let session_value = SessionValue::of(&stream).map_err(TransportError::KeyExchange)?;
        Ok::<PeerLink, TransportError>(PeerLink {
            stream,
            session_value,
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

/// Reads the preamble of an accepted connection and exchanges keys, within `timeout` in all: the
/// connection of a peer on `chain_id`, or an error if it names another network, is not ours, does
/// not complete the key exchange, or is silent. Another network is refused before any key is
/// made. The caller has already decided that the address may connect.
pub async fn accept_peer(
    mut stream: TcpStream,
    addr: SocketAddr,
    chain_id: ChainId,
    timeout: Duration,
) -> Result<PeerLink, TransportError> {
    let establish = async {
        let preamble = read_preamble(&mut stream).await?;
        if preamble.chain_id != chain_id {
            return Err(TransportError::OtherNetwork(preamble.chain_id));
        }
        tune(&stream)?;
        let stream = encrypt_accepted(stream)
            .await
            .map_err(TransportError::KeyExchange)?;
        let session_value = SessionValue::of(&stream).map_err(TransportError::KeyExchange)?;
        Ok(PeerLink {
            stream,
            session_value,
            addr,
            direction: Direction::Inbound,
        })
    };
    tokio::time::timeout(timeout, establish)
        .await
        .map_err(|_| TransportError::Timeout)?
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
