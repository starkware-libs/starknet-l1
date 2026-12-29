//! A stale tip over localhost (design §1.1): a node whose chain's tip does not change opens
//! one outbound connection more than its slots, and then closes the one it made last.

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

use std::time::Duration;

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;

use crate::test_peer::{
    FromNode, NOT_WITHIN_A_TEST, ToNode, WAIT, accept_dial, exchange_handshakes, spawn_node,
    tell_address,
};

/// A peer that dials `node` tells it of the address `listener` is at, and the node dials it:
/// the two ends of the connection the node made, with the handshakes exchanged.
async fn have_dialed(node: &NodeHandle, listener: &TcpListener) -> (FromNode, ToNode) {
    // The teller's connection closes when this returns, which changes nothing: the node has
    // the address by then.
    let _teller = tell_address(node, listener.local_addr().unwrap()).await;
    let (from_node, to_node) = accept_dial(listener).await;
    exchange_handshakes(from_node, to_node, node.local_addr().unwrap()).await
}

/// A node with one outbound slot, which a peer of its book holds, and a tip that no block
/// changes: once the tip is stale it dials a second address of its book, and then closes
/// that connection, the one made last, as neither peer brought a block. The first peer's
/// connection stays: the node still answers its `Ping`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_with_a_stale_tip_dials_one_more_peer_and_closes_the_one_made_last() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.feeler_interval = NOT_WITHIN_A_TEST;
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 0;
        // A tip is stale as soon as it is checked, every tick.
        config.stale_tip_block_intervals = 0;
        config.stale_tip_check_interval = Duration::ZERO;
        config.extra_outbound_check_interval = Duration::ZERO;
        config.extra_outbound_min_age = Duration::ZERO;
    })
    .await;
    let first_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut from_node_to_first, mut first_to_node) = have_dialed(&node, &first_listener).await;

    let extra_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut from_node_to_extra, _extra_to_node) = have_dialed(&node, &extra_listener).await;
    let closed = tokio::time::timeout(WAIT, async {
        while read_message(&mut from_node_to_extra).await.is_ok() {}
    })
    .await;
    assert!(
        closed.is_ok(),
        "the node kept the connection it made beyond its outbound slots"
    );

    let nonce = PingNonce(0x5eed);
    write_message(&mut first_to_node, &Message::Ping(nonce))
        .await
        .unwrap();
    // Before its answer the node asked the first peer for addresses, and may have announced
    // its own.
    let pong = tokio::time::timeout(WAIT, async {
        loop {
            let (message, _) = read_message(&mut from_node_to_first)
                .await
                .expect("the node closed the connection that held its outbound slot");
            if matches!(message, Message::Pong(_)) {
                return message;
            }
        }
    })
    .await
    .expect("no answer to the first peer's ping in time");
    assert_eq!(pong, Message::Pong(nonce));
}
