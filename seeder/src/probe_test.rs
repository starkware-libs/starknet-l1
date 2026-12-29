use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::{PeerAddress, SeenAddress};
use starknet_pq_net::encrypted_stream::EncryptedStream;
use starknet_pq_net::framing::{FrameError, encode_frame, read_message, write_message};
use starknet_pq_net::transport::{TransportError, accept_peer};
use starknet_pq_p2p::hash::{BlockHash, Digest};
use starknet_pq_p2p::message::{Handshake, Message};
use starknet_pq_p2p::units::{ChainId, ConnectionNonce, PingNonce, ProtocolVersion};
use starknet_pq_pow::work::Work;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{MAX_BYTES_PER_VISIT, NodeReport, VisitError, VisitTimeouts, visit};
use crate::node_table::NodeClaims;

const WAIT: Duration = Duration::from_secs(20);
/// Long enough that no step of a visit runs out of time on its own.
const NO_TIMEOUTS: VisitTimeouts = VisitTimeouts {
    dial: WAIT,
    handshake: WAIT,
    answer: WAIT,
};
const SHORT: Duration = Duration::from_millis(50);
const CLAIMS: NodeClaims = NodeClaims {
    version: ProtocolVersion::V1,
    work: Work::from_be_bytes([1; 32]),
};

fn handshake(chain_id: ChainId) -> Message {
    Message::Handshake(Handshake {
        version: CLAIMS.version,
        chain_id,
        relay_txs: true,
        head: BlockHash(Digest([7; 32])),
        work: CLAIMS.work,
        nonce: ConnectionNonce(1),
        observed_address: PeerAddress::new(SocketAddr::from(([8, 1, 0, 2], 5000))),
    })
}

/// A stand-in for a node, which `behave` drives once the connection is encrypted. The task ends
/// with what `behave` returns.
async fn spawn_node<Behavior>(
    behave: impl FnOnce(EncryptedStream) -> Behavior + Send + 'static,
) -> (SocketAddr, JoinHandle<Behavior::Output>)
where
    Behavior: Future<Output: Send> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_address = listener.local_addr().unwrap();
    let node = tokio::spawn(async move {
        let (stream, visitor) = listener.accept().await.unwrap();
        let link = accept_peer(stream, visitor, ChainId::TESTNET, WAIT)
            .await
            .unwrap();
        behave(link.stream).await
    });
    (node_address, node)
}

#[tokio::test]
async fn a_visit_brings_back_the_claims_and_the_addresses() {
    let told = SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([8, 1, 0, 1], 9000))),
        last_seen: 5,
    };
    let (address, node) = spawn_node(move |mut stream| async move {
        write_message(&mut stream, &handshake(ChainId::TESTNET))
            .await
            .unwrap();
        let (Message::Handshake(visitor), _) = read_message(&mut stream).await.unwrap() else {
            panic!("the visitor's first message is not a handshake");
        };
        // It claims no work, so that a node does not sync with it, and wants no transactions.
        assert_eq!(visitor.work, Work::ZERO);
        assert_eq!(visitor.head, BlockHash(Digest([7; 32])));
        assert!(!visitor.relay_txs);
        assert_eq!(read_message(&mut stream).await.unwrap().0, Message::GetAddr);
        // Another message first.
        for message in [Message::Ping(PingNonce(1)), Message::Addr(vec![told])] {
            write_message(&mut stream, &message).await.unwrap();
        }
        visitor
    })
    .await;
    let report = visit(address, ChainId::TESTNET, NO_TIMEOUTS).await.unwrap();
    assert_eq!(
        report,
        NodeReport {
            claims: CLAIMS,
            addresses: vec![told],
        }
    );
    // The node learns the address others reach it at.
    let visitor = node.await.unwrap();
    assert_eq!(visitor.observed_address, PeerAddress::new(address));
}

#[tokio::test]
async fn a_node_that_tells_no_addresses_is_up_all_the_same() {
    let (address, _node) = spawn_node(|mut stream| async move {
        write_message(&mut stream, &handshake(ChainId::TESTNET))
            .await
            .unwrap();
        // Reads until the visitor leaves.
        while read_message(&mut stream).await.is_ok() {}
    })
    .await;
    let timeouts = VisitTimeouts {
        answer: SHORT,
        ..NO_TIMEOUTS
    };
    let report = visit(address, ChainId::TESTNET, timeouts).await.unwrap();
    assert_eq!(
        report,
        NodeReport {
            claims: CLAIMS,
            addresses: Vec::new(),
        }
    );
}

#[tokio::test]
async fn a_visit_reads_a_bounded_number_of_bytes() {
    let told = SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([8, 1, 0, 1], 9000))),
        last_seen: 5,
    };
    let handshake_frame = encode_frame(&handshake(ChainId::TESTNET));
    let ping_frame = encode_frame(&Message::Ping(PingNonce(1)));
    let answer_frame = encode_frame(&Message::Addr(vec![told]));
    let num_bytes_for_pings =
        usize::try_from(MAX_BYTES_PER_VISIT).unwrap() - handshake_frame.len() - answer_frame.len();
    let max_pings = num_bytes_for_pings / ping_frame.len();
    for (num_pings, addresses) in [(max_pings, vec![told]), (max_pings + 1, Vec::new())] {
        let bytes = [
            handshake_frame.clone(),
            ping_frame.repeat(num_pings),
            answer_frame.clone(),
        ]
        .concat();
        let (address, _node) = spawn_node(move |mut stream| async move {
            // The visitor may leave before it has read everything.
            let _ = stream.write_all(&bytes).await;
            let _ = stream.flush().await;
            while read_message(&mut stream).await.is_ok() {}
        })
        .await;
        let report = visit(address, ChainId::TESTNET, NO_TIMEOUTS).await.unwrap();
        assert_eq!(report.addresses, addresses, "after {num_pings} pings");
    }
}

#[tokio::test]
async fn a_peer_that_is_no_node_of_the_network_is_refused() {
    let (address, _node) = spawn_node(|mut stream| async move {
        write_message(&mut stream, &handshake(ChainId::DEVNET))
            .await
            .unwrap();
    })
    .await;
    assert!(matches!(
        visit(address, ChainId::TESTNET, NO_TIMEOUTS).await,
        Err(VisitError::OtherNetwork(ChainId::DEVNET))
    ));

    let (address, _node) = spawn_node(|mut stream| async move {
        write_message(&mut stream, &Message::GetAddr).await.unwrap();
    })
    .await;
    assert!(matches!(
        visit(address, ChainId::TESTNET, NO_TIMEOUTS).await,
        Err(VisitError::NoHandshake)
    ));

    // A frame longer than any message.
    let (address, _node) = spawn_node(|mut stream| async move {
        stream.write_u32_le(u32::MAX).await.unwrap();
    })
    .await;
    assert!(matches!(
        visit(address, ChainId::TESTNET, NO_TIMEOUTS).await,
        Err(VisitError::Frame(FrameError::TooLong { .. }))
    ));
}

#[tokio::test]
async fn a_silent_peer_runs_out_of_time_and_a_closed_port_is_an_error() {
    let (address, node) = spawn_node(|stream| async move {
        // Holds the connection until the test ends.
        std::future::pending::<()>().await;
        drop(stream);
    })
    .await;
    let timeouts = VisitTimeouts {
        handshake: SHORT,
        ..NO_TIMEOUTS
    };
    assert!(matches!(
        visit(address, ChainId::TESTNET, timeouts).await,
        Err(VisitError::HandshakeTimedOut)
    ));
    node.abort();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed = listener.local_addr().unwrap();
    drop(listener);
    assert!(matches!(
        visit(closed, ChainId::TESTNET, NO_TIMEOUTS).await,
        Err(VisitError::Transport(TransportError::Io(_)))
    ));
}
