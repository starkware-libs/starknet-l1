//! Full inbound slots over localhost (design §1.4): a node closes one inbound connection
//! that nothing protects to take a new one, and refuses the new one when there is none.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/test_config.rs"]
mod test_config;
#[path = "common/test_peer.rs"]
#[expect(
    dead_code,
    reason = "this flow uses some of the helpers of a hand-driven peer"
)]
mod test_peer;

use std::io;
use std::net::SocketAddr;

use starknet_pq_net::encrypted_stream::{EncryptedStream, encrypt_dialed};
use starknet_pq_net::framing::{FrameError, Preamble, read_message, write_message, write_preamble};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::{TransportError, dial};
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpStream;

use crate::test_config::NETWORK;
use crate::test_peer::{
    FromNode, NOT_WITHIN_A_TEST, ToNode, WAIT, dialing_peer, next_message, spawn_node,
};

/// The most inbound connections that are all protected when none answered a `Ping` or sent
/// a transaction or a block: 4 for their network groups, 8 for their pings, 4 for their
/// transactions and 4 for their blocks.
const NUM_PROTECTED: usize = 20;

/// With one connection more than are protected, the node closes exactly one for a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_with_full_inbound_slots_closes_one_connection_for_a_new_one() {
    let node = spawn_node_with_inbound_slots(NUM_PROTECTED + 1).await;
    let mut peers = Vec::new();
    for _ in 0..=NUM_PROTECTED {
        peers.push(dialing_peer(&node).await);
    }

    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    assert!(answers_a_ping(&mut from_node, &mut to_node).await);
    let mut num_closed = 0;
    for (from_node, to_node) in &mut peers {
        if !answers_a_ping(from_node, to_node).await {
            num_closed += 1;
        }
    }
    assert_eq!(num_closed, 1);
}

/// With as many connections as are protected, the node closes the new one and keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_refuses_a_new_connection_when_every_inbound_one_is_protected() {
    let node = spawn_node_with_inbound_slots(NUM_PROTECTED).await;
    let mut peers = Vec::new();
    for _ in 0..NUM_PROTECTED {
        peers.push(dialing_peer(&node).await);
    }

    let refused = dial(node.local_addr().unwrap(), NETWORK, WAIT).await;
    assert!(
        matches!(
            refused,
            Err(TransportError::Io(_) | TransportError::KeyExchange(_))
        ),
        "the node answered a connection past its cap: {refused:?}"
    );
    assert_eq!(node.discovery_counts().num_inbound_refused, 1);
    for (from_node, to_node) in &mut peers {
        assert!(answers_a_ping(from_node, to_node).await);
    }
}

/// A connection that has sent no preamble holds an inbound slot, and is closed for a new
/// one like a peer's. The others are open: each gets the node's handshake once it sends
/// its preamble and exchanges keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_whose_preamble_is_awaited_is_closed_for_a_new_one() {
    let node = spawn_node_with_inbound_slots(NUM_PROTECTED + 1).await;
    let node_address = node.local_addr().unwrap();
    let mut silent_connections = Vec::new();
    for _ in 0..=NUM_PROTECTED {
        silent_connections.push(TcpStream::connect(node_address).await.unwrap());
    }

    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    assert!(answers_a_ping(&mut from_node, &mut to_node).await);
    let mut num_closed = 0;
    for connection in silent_connections {
        let Ok(stream) = tokio::time::timeout(WAIT, open_session(connection, node_address))
            .await
            .expect("neither a session nor the end of the connection in time")
        else {
            num_closed += 1;
            continue;
        };
        let (mut from_node, _to_node) = tokio::io::split(stream);
        let first_message = next_message(&mut from_node).await;
        assert!(
            matches!(first_message, Message::Handshake(_)),
            "not the node's handshake: {first_message:?}"
        );
    }
    assert_eq!(num_closed, 1);
}

/// Sends the preamble on `connection` and exchanges keys with the node at `node_address`.
async fn open_session(
    mut connection: TcpStream,
    node_address: SocketAddr,
) -> io::Result<EncryptedStream> {
    write_preamble(&mut connection, &Preamble { chain_id: NETWORK }).await?;
    encrypt_dialed(connection, node_address).await
}

/// A node that takes `max_inbound` inbound connections and waits for a preamble, and for
/// the answer to a `Ping`, longer than a test runs.
async fn spawn_node_with_inbound_slots(max_inbound: usize) -> NodeHandle {
    spawn_node(|config| {
        config.peer_manager.max_inbound = max_inbound;
        config.accept_timeout = NOT_WITHIN_A_TEST;
        config.ping_interval = NOT_WITHIN_A_TEST;
    })
    .await
}

/// Whether the node answers a `Ping` on the connection, which it does while the connection
/// is open; `false` if the node closed it.
async fn answers_a_ping(from_node: &mut FromNode, to_node: &mut ToNode) -> bool {
    let nonce = PingNonce(0x5eed);
    if write_message(to_node, &Message::Ping(nonce)).await.is_err() {
        return false;
    }
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let answer = tokio::time::timeout_at(deadline, read_message(from_node))
            .await
            .expect("neither an answer to a ping nor the end of the connection in time");
        match answer {
            Ok((Message::Pong(answered), _)) if answered == nonce => return true,
            // Something else the node had to say first.
            Ok(_) => {}
            Err(FrameError::Io(_)) => return false,
            Err(error) => panic!("the node sent what is no message: {error:?}"),
        }
    }
}
