//! Seeds over localhost (design §1.1): a node that knows no address asks its seed and dials
//! the address the seed has.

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

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_net::transport::accept_peer;
use starknet_pq_p2p::message::Message;
use tokio::net::TcpListener;

use crate::test_config::NETWORK;
use crate::test_peer::{NOT_WITHIN_A_TEST, WAIT, answer_handshake, next_message, spawn_node};

/// A node with no peer and an empty address book is given one seed, the `ip:port` of a
/// listener, which the resolver gives back as it is. The node dials it, as an address of its
/// book: its handshake asks for transaction announcements, and it asks the peer for
/// addresses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_with_an_empty_book_dials_the_address_its_seed_has() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed = listener.local_addr().unwrap().to_string();
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_blocks_only = 0;
        config.seeds = vec![seed];
    })
    .await;

    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the address of its seed in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    let (node_handshake, mut from_node, _to_node) =
        answer_handshake(from_node, to_node, node.local_addr().unwrap()).await;
    assert!(node_handshake.relay_txs);
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
}
