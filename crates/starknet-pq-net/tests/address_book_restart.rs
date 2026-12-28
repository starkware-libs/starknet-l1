//! A node keeps its address book over a restart (design §1.5): one started on the file
//! another wrote tells a peer the address that one heard of.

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
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use starknet_pq_discovery::{AddressBook, AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::framing::write_message;
use starknet_pq_net::service::{NodeHandle, ServiceConfig};
use starknet_pq_net::transport::accept_peer;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use crate::test_config::NETWORK;
use crate::test_peer::{
    NOT_WITHIN_A_TEST, WAIT, dialing_peer, exchange_handshakes, next_message, spawn_node_with_task,
    try_spawn_node,
};

/// The address a peer tells the node, at which nothing listens.
fn heard_of() -> PeerAddress {
    PeerAddress::new(SocketAddr::from(([127, 0, 0, 1], 1)))
}

/// The configuration of a node of a private network that keeps its book in `file`, writes it
/// only when it stops, and dials no address it hears of.
fn keeps_book_in(file: &Path) -> impl FnOnce(&mut ServiceConfig) {
    let file = file.to_path_buf();
    move |config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 0;
        config.feeler_interval = NOT_WITHIN_A_TEST;
        config.address_book_save_interval = NOT_WITHIN_A_TEST;
        config.address_book_file = Some(file);
    }
}

/// A peer dials `node` and tells it [`heard_of`], and the node has handled that when this
/// returns: it answered the `Ping` sent after it.
async fn tell_the_address(node: &NodeHandle) {
    let (mut from_node, mut to_node) = dialing_peer(node).await;
    let told = Message::Addr(vec![SeenAddress {
        address: heard_of(),
        last_seen: now_secs(),
    }]);
    write_message(&mut to_node, &told).await.unwrap();
    expect_pong(&mut from_node, &mut to_node).await;
}

/// Sends the node a `Ping` and asserts that it answers with the `Pong`: the node handles a
/// peer's messages in order, so it has handled what the peer sent before. An `Addr` may come
/// first, the node's announcement of its own address, which it sends at a time it draws.
async fn expect_pong(from_node: &mut OwnedReadHalf, to_node: &mut OwnedWriteHalf) {
    let nonce = PingNonce(0x5eed);
    write_message(to_node, &Message::Ping(nonce)).await.unwrap();
    let mut answer = next_message(from_node).await;
    if matches!(answer, Message::Addr(_)) {
        answer = next_message(from_node).await;
    }
    assert_eq!(answer, Message::Pong(nonce));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_started_on_the_book_another_stored_tells_the_address_that_one_heard_of() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("address_book");
    let (first_node, first_task) = spawn_node_with_task(keeps_book_in(&file)).await;
    tell_the_address(&first_node).await;
    first_node.shutdown().await.unwrap();
    tokio::time::timeout(WAIT, first_task)
        .await
        .expect("the node did not stop in time")
        .unwrap();

    let (second_node, _second_task) = spawn_node_with_task(keeps_book_in(&file)).await;
    let (mut from_node, mut to_node) = dialing_peer(&second_node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    let Message::Addr(shared) = next_message(&mut from_node).await else {
        panic!("the node's answer to a `GetAddr` is not an `Addr`");
    };
    let shared_addresses: Vec<PeerAddress> = shared.iter().map(|seen| seen.address).collect();
    assert_eq!(shared_addresses, [heard_of()]);
}

/// The book learns how a dial ended (design §1.1): an address the node dialed, whose
/// handshake it took, is stored in the tried table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn address_of_a_dialed_peer_that_answered_is_stored_as_tried() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("address_book");
    let configure = keeps_book_in(&file);
    let (node, task) = spawn_node_with_task(|config| {
        configure(config);
        config.peer_manager.max_outbound = 1;
    })
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let heard_of = PeerAddress::new(listener.local_addr().unwrap());
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(&node).await;
    let told = Message::Addr(vec![SeenAddress {
        address: heard_of,
        last_seen: now_secs(),
    }]);
    write_message(&mut teller_to_node, &told).await.unwrap();

    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the address it heard of in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = link.stream.into_split();
    let (mut from_node, mut to_node) =
        exchange_handshakes(from_node, to_node, node.local_addr().unwrap()).await;
    // The node has taken the handshake once it answers a `Ping` sent after it.
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    expect_pong(&mut from_node, &mut to_node).await;

    node.shutdown().await.unwrap();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("the node did not stop in time")
        .unwrap();
    let stored =
        AddressBook::decode(&fs::read(&file).unwrap(), AddressPolicy::PrivateNetwork).unwrap();
    assert!(stored.contains(heard_of));
    assert_eq!((stored.num_new(), stored.num_tried()), (0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_node_writes_its_book_at_the_save_interval() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("address_book");
    let configure = keeps_book_in(&file);
    let (node, _task) = spawn_node_with_task(|config| {
        configure(config);
        config.address_book_save_interval = Duration::from_millis(20);
    })
    .await;
    tell_the_address(&node).await;

    let deadline = Instant::now() + WAIT;
    loop {
        // A file that is not there yet, or one from before the node heard of the address.
        let is_stored = fs::read(&file).is_ok_and(|bytes| {
            AddressBook::decode(&bytes, AddressPolicy::PrivateNetwork)
                .expect("the node renames a whole book into place")
                .contains(heard_of())
        });
        if is_stored {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the running node did not store the address it heard of in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_does_not_start_on_a_file_that_is_no_book() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("address_book");
    fs::write(&file, b"not a book").unwrap();

    let Err(error) = try_spawn_node(keeps_book_in(&file)).await else {
        panic!("the node started on a file that is no address book");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    // The file is left for the operator to look at.
    assert_eq!(fs::read(&file).unwrap(), b"not a book");
}
