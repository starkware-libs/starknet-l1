//! One visit to a node: connect, exchange handshakes, ask for addresses, leave. The transport, the
//! frames and the messages are the node's own.

use core::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::{PeerAddress, SeenAddress};
use starknet_pq_net::framing::{FrameError, read_message, write_message};
use starknet_pq_net::transport::{TransportError, dial};
use starknet_pq_p2p::message::{Handshake, Message};
use starknet_pq_p2p::units::{ChainId, ConnectionNonce, ProtocolVersion};
use starknet_pq_pow::work::Work;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, split};
use tokio::time::timeout;

use crate::node_table::NodeClaims;

/// The most bytes the seeder reads from a node in one visit. A node's handshake and a full answer
/// take under 30 KB; the rest is room for a block announced meanwhile. The protocol's own limit is
/// 40 MiB a message, too much to hold for every visit under way.
const MAX_BYTES_PER_VISIT: u64 = 4 << 20;

/// How long each step of a visit may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisitTimeouts {
    /// To connect and exchange keys.
    pub dial: Duration,
    /// From the encrypted connection to the node's handshake.
    pub handshake: Duration,
    /// From the question to the node's addresses.
    pub answer: Duration,
}

/// What a visit learned from a node that is up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeReport {
    pub claims: NodeClaims,
    /// The addresses the node told of: none if it knows too few to share any, or did not answer in
    /// time.
    pub addresses: Vec<SeenAddress>,
}

/// Why a visit did not find a node of the network.
#[derive(Debug)]
pub enum VisitError {
    Transport(TransportError),
    Frame(FrameError),
    HandshakeTimedOut,
    /// The first message was not a handshake.
    NoHandshake,
    OtherNetwork(ChainId),
}

impl fmt::Display for VisitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Frame(error) => write!(formatter, "{error}"),
            Self::HandshakeTimedOut => formatter.write_str("no handshake in time"),
            Self::NoHandshake => formatter.write_str("the first message was not a handshake"),
            Self::OtherNetwork(chain_id) => write!(formatter, "a node of chain {chain_id}"),
        }
    }
}

impl std::error::Error for VisitError {}

/// Visits the node at `address` on the network `chain_id`. A node counts as up once its handshake
/// is read and answered, whether or not it then tells addresses.
///
/// # Errors
///
/// See [`VisitError`].
pub async fn visit(
    address: SocketAddr,
    chain_id: ChainId,
    timeouts: VisitTimeouts,
) -> Result<NodeReport, VisitError> {
    let link = dial(address, chain_id, timeouts.dial)
        .await
        .map_err(VisitError::Transport)?;
    let (from_node, mut to_node) = split(link.stream);
    let mut from_node = from_node.take(MAX_BYTES_PER_VISIT);
    let claims = timeout(
        timeouts.handshake,
        exchange_handshakes(&mut from_node, &mut to_node, address, chain_id),
    )
    .await
    .map_err(|_| VisitError::HandshakeTimedOut)??;
    let addresses =
        match timeout(timeouts.answer, ask_addresses(&mut from_node, &mut to_node)).await {
            Ok(Ok(addresses)) => addresses,
            // The node is up all the same.
            Ok(Err(_)) | Err(_) => Vec::new(),
        };
    Ok(NodeReport { claims, addresses })
}

/// Reads the node's handshake, which it sends as soon as a connection is up, and answers it. The
/// answer tells the node that others reach it at `address`.
async fn exchange_handshakes(
    from_node: &mut (impl AsyncRead + Unpin),
    to_node: &mut (impl AsyncWrite + Unpin),
    address: SocketAddr,
    chain_id: ChainId,
) -> Result<NodeClaims, VisitError> {
    let (message, _) = read_message(from_node).await.map_err(VisitError::Frame)?;
    let Message::Handshake(theirs) = message else {
        return Err(VisitError::NoHandshake);
    };
    if theirs.chain_id != chain_id {
        return Err(VisitError::OtherNetwork(theirs.chain_id));
    }
    let ours = Handshake {
        version: ProtocolVersion::V1,
        chain_id,
        relay_txs: false,
        // The seeder has no chain. It names the node's own head, with no work, so that the node
        // does not start a sync with it.
        head: theirs.head,
        work: Work::ZERO,
        nonce: ConnectionNonce(rand::random()),
        observed_address: PeerAddress::new(address),
    };
    write_message(to_node, &Message::Handshake(ours))
        .await
        .map_err(|error| VisitError::Frame(error.into()))?;
    Ok(NodeClaims {
        version: theirs.version,
        work: theirs.work,
    })
}

/// Asks the node for addresses and returns the first it tells, passing over other messages. That is
/// its answer: a node tells a peer that dialed it no address before the peer asks.
async fn ask_addresses(
    from_node: &mut (impl AsyncRead + Unpin),
    to_node: &mut (impl AsyncWrite + Unpin),
) -> Result<Vec<SeenAddress>, FrameError> {
    write_message(to_node, &Message::GetAddr).await?;
    loop {
        if let (Message::Addr(addresses), _) = read_message(from_node).await? {
            return Ok(addresses);
        }
    }
}

#[cfg(test)]
#[path = "probe_test.rs"]
mod probe_test;
