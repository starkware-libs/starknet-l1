//! How a dial of an address from the book ended reaches the book (design §1.1): an address
//! whose peer left before its handshake, and one whose peer answered, are both tried, so the
//! node does not dial them again at once.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/discovery_figures.rs"]
mod discovery_figures;
#[path = "common/test_config.rs"]
mod test_config;
#[path = "common/test_peer.rs"]
mod test_peer;

use std::time::Duration;

use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::framing::write_message;
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::accept_peer;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;

use crate::discovery_figures::counts_once;
use crate::test_config::NETWORK;
use crate::test_peer::{
    FromNode, NOT_WITHIN_A_TEST, ToNode, WAIT, dialing_peer, exchange_handshakes, next_message,
    spawn_node,
};

/// Many times the 20 ms after which a test's node refills its dials, when the book chooses
/// its one address again unless the address was tried.
const SEVERAL_REFILLS: Duration = Duration::from_millis(500);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn address_whose_peer_left_before_its_handshake_is_not_dialed_again_at_once() {
    let node = spawn_dialing_node().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _teller = tell_the_address_of(&node, &listener).await;

    let connection = accept_dial(&listener).await;
    drop(connection);
    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    counts_once(&node, "the dial failed", |counts| {
        counts.dials_failed == [0, 1, 0, 0]
    })
    .await;
    assert_no_dial(&listener).await;
    let counts = node.discovery_counts();
    assert_eq!(counts.dials_started, [0, 1, 0, 0]);
    assert_eq!(counts.dials_answered, [0, 0, 0, 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn address_whose_peer_answered_and_left_is_not_dialed_again_at_once() {
    let node = spawn_dialing_node().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _teller = tell_the_address_of(&node, &listener).await;

    let (from_node, to_node) = accept_dial(&listener).await;
    let (mut from_node, mut to_node) =
        exchange_handshakes(from_node, to_node, node.local_addr().unwrap()).await;
    // The node has taken the handshake once it answers a `Ping` sent after it. Before the
    // `Pong` it asks for addresses and may announce its own.
    let nonce = PingNonce(0x5eed);
    write_message(&mut to_node, &Message::Ping(nonce))
        .await
        .unwrap();
    loop {
        match next_message(&mut from_node).await {
            Message::GetAddr | Message::Addr(_) => {}
            answer => {
                assert_eq!(answer, Message::Pong(nonce));
                break;
            }
        }
    }
    drop((from_node, to_node));
    assert_no_dial(&listener).await;
}

/// A node of a private network with one outbound slot, which sends no ping within a test.
async fn spawn_dialing_node() -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 1;
    })
    .await
}

/// A peer dials `node` and tells it the address of `listener`, the one address of its book.
/// The peer's connection is returned to be kept open.
async fn tell_the_address_of(node: &NodeHandle, listener: &TcpListener) -> (FromNode, ToNode) {
    let (from_node, mut to_node) = dialing_peer(node).await;
    let told = Message::Addr(vec![SeenAddress {
        address: PeerAddress::new(listener.local_addr().unwrap()),
        last_seen: now_secs(),
    }]);
    write_message(&mut to_node, &told).await.unwrap();
    (from_node, to_node)
}

/// The connection the node dials to `listener`, with its preamble taken.
async fn accept_dial(listener: &TcpListener) -> (FromNode, ToNode) {
    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the address it heard of in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    tokio::io::split(link.stream)
}

/// Asserts that the node does not dial `listener` within [`SEVERAL_REFILLS`]. A fixed wait,
/// to show that nothing was dialed.
async fn assert_no_dial(listener: &TcpListener) {
    let dialed = tokio::time::timeout(SEVERAL_REFILLS, listener.accept()).await;
    assert!(dialed.is_err(), "the node dialed the address again at once");
}
