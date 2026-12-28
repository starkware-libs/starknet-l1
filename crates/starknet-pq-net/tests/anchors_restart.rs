//! A node keeps its anchors over a restart (design §1.5): one started on the file another
//! wrote dials, for blocks alone, the peer that one was connected to for blocks alone.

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

use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use starknet_pq_discovery::{
    AddressBook, AddressPolicy, AddressReport, BookKey, PeerAddress, SeenAddress,
};
use starknet_pq_net::framing::write_message;
use starknet_pq_net::service::{NodeHandle, ServiceConfig};
use starknet_pq_net::transport::accept_peer;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::task::JoinHandle;

use crate::test_config::NETWORK;
use crate::test_peer::{
    NOT_WITHIN_A_TEST, WAIT, answer_handshake, dialing_peer, next_message, spawn_node_with_task,
};

/// The configuration of a node of a private network that keeps its anchors in `file` and
/// whose one outbound slot is for blocks alone.
fn keeps_anchors_in(file: &Path) -> impl FnOnce(&mut ServiceConfig) {
    let file = file.to_path_buf();
    move |config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 1;
        config.feeler_interval = NOT_WITHIN_A_TEST;
        config.anchors_file = Some(file);
    }
}

/// Takes the connection a node at `node_address` dials to `listener` and answers its
/// handshake, which must ask for no transaction announcements. The node has taken the
/// answer when this returns: it answered a `Ping` sent after it.
async fn accept_blocks_only_dial(
    listener: &TcpListener,
    node_address: SocketAddr,
) -> (OwnedReadHalf, OwnedWriteHalf) {
    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the listener in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = link.stream.into_split();
    let (node_handshake, mut from_node, mut to_node) =
        answer_handshake(from_node, to_node, node_address).await;
    assert!(
        !node_handshake.relay_txs,
        "the node asked a peer it dialed for blocks alone for transaction announcements"
    );
    let nonce = PingNonce(0x5eed);
    write_message(&mut to_node, &Message::Ping(nonce))
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Pong(nonce));
    (from_node, to_node)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_started_on_the_anchors_another_stored_dials_that_one_s_blocks_only_peer() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("anchors");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

    // The first node hears of the listener, dials it for blocks alone and stops.
    let (first_node, first_task) = spawn_node_with_task(keeps_anchors_in(&file)).await;
    let _first_connection = have_dialed_for_blocks_alone(&first_node, &listener).await;
    stop(first_node, first_task).await;
    assert!(file.exists(), "the node stored no anchors when it stopped");

    // The second node's book holds another address, which it would dial into its one slot
    // if it did not dial the anchor first.
    let other_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = PeerAddress::new(other_listener.local_addr().unwrap());
    let mut book = AddressBook::new(BookKey::new([7; 32]), AddressPolicy::PrivateNetwork);
    let report = AddressReport {
        address: other,
        last_seen: now_secs(),
        source: other,
        time_penalty_secs: 0,
    };
    assert!(book.add(report, now_secs(), 0));
    let book_file = directory.path().join("address_book");
    fs::write(&book_file, book.encode()).unwrap();
    let (second_node, second_task) = spawn_node_with_task(|config| {
        keeps_anchors_in(&file)(config);
        config.address_book_file = Some(book_file);
    })
    .await;
    assert!(
        !file.exists(),
        "the node left the anchors file it read in place"
    );
    let _second_connection =
        accept_blocks_only_dial(&listener, second_node.local_addr().unwrap()).await;

    // Stopped while connected to the anchor, it stores it again.
    stop(second_node, second_task).await;
    // A count of one, then the tag, the four bytes and the port of an IPv4 address.
    let mut expected = vec![1, 0, 0, 0, 1, 127, 0, 0, 1];
    expected.extend_from_slice(&listener.local_addr().unwrap().port().to_le_bytes());
    assert_eq!(fs::read(&file).unwrap(), expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_that_had_no_blocks_only_peer_stores_no_anchors() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("anchors");
    let (node, task) = spawn_node_with_task(keeps_anchors_in(&file)).await;
    stop(node, task).await;
    assert!(!file.exists());
}

/// A peer the caller names is dialed to carry everything at the next start, so it is no
/// anchor, though the connection the node has to it is for blocks alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocks_only_peer_the_caller_then_names_is_not_stored_as_an_anchor() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("anchors");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (node, task) = spawn_node_with_task(keeps_anchors_in(&file)).await;
    let _connection = have_dialed_for_blocks_alone(&node, &listener).await;
    node.add_static_peer(listener.local_addr().unwrap())
        .await
        .unwrap();
    stop(node, task).await;
    assert!(!file.exists());
}

/// A peer tells `node` the address of `listener`, and the node dials it for blocks alone.
async fn have_dialed_for_blocks_alone(
    node: &NodeHandle,
    listener: &TcpListener,
) -> (OwnedReadHalf, OwnedWriteHalf) {
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(node).await;
    let told = Message::Addr(vec![SeenAddress {
        address: PeerAddress::new(listener.local_addr().unwrap()),
        last_seen: now_secs(),
    }]);
    write_message(&mut teller_to_node, &told).await.unwrap();
    accept_blocks_only_dial(listener, node.local_addr().unwrap()).await
}

/// Stops `node` and waits for its service, which stores the anchors as it ends.
async fn stop(node: NodeHandle, task: JoinHandle<()>) {
    node.shutdown().await.unwrap();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the node did not stop in time")
        .unwrap();
}
