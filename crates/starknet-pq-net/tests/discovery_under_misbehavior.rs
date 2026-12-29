//! A node keeps its limits, and keeps finding and serving other peers, while a peer misbehaves
//! (design §1.1, §1.5): one that stays silent, tells too many addresses, takes the inbound
//! slots, tells addresses nothing listens at, or tells the address of a host that is no node.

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

use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::framing::write_message;
use starknet_pq_net::service::{NodeHandle, ServiceConfig};
use starknet_pq_net::transport::{accept_peer, dial};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::{MAX_ADDRESSES_PER_MESSAGE, Message};
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;

use crate::discovery_figures::counts_once;
use crate::test_config::NETWORK;
use crate::test_peer::{
    FromNode, NOT_WITHIN_A_TEST, ToNode, WAIT, dialing_peer, exchange_handshakes, next_message,
    spawn_node, try_spawn_node_with_handshake_deadline,
};

/// Many times the 20 ms after which a test's node refills its dials.
const SEVERAL_REFILLS: Duration = Duration::from_millis(500);

/// A peer the node dialed that opens the connection and never sends its handshake holds the
/// node's outbound slot until the handshake deadline, and no longer: the node closes the
/// connection, counts the dial as failed and refuses the peer's IP for a while (design §4.8).
/// A peer already connected from that IP, as every peer of this test is, stays and is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_dialed_peer_loses_its_slot_and_connected_peers_of_its_ip_stay() {
    // The node counts whole seconds, so its own peers have between two and three to answer.
    let handshake_deadline = Duration::from_secs(3);
    let (node, _task) = try_spawn_node_with_handshake_deadline(handshake_deadline, quiet_node(1))
        .await
        .unwrap();
    let silent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(&node).await;
    let silent_address = seen_now(silent_listener.local_addr().unwrap());
    write_message(&mut teller_to_node, &Message::Addr(vec![silent_address]))
        .await
        .unwrap();
    let (stream, addr) = tokio::time::timeout(WAIT, silent_listener.accept())
        .await
        .expect("the node did not dial the silent peer in time")
        .unwrap();
    // Held open to the end of the test: it is the node that gives up.
    let _silent_link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();

    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    let counts = counts_once(&node, "the silent peer lost its slot", |counts| {
        counts.dials_failed == [0, 1, 0, 0] && counts.sizes.num_full_relay_outbound == 0
    })
    .await;
    assert_eq!(counts.dials_started, [0, 1, 0, 0]);
    assert_eq!(counts.dials_answered, [0, 0, 0, 0]);
    assert_eq!(counts.sizes.num_inbound, 2);
    assert_answers_ping(&mut from_node, &mut to_node).await;

    // The connection opens by the system's hand, and the node closes it for the ban.
    let _refused = dial(node.local_addr().unwrap(), NETWORK, WAIT).await;
    counts_once(&node, "the banned host was refused", |counts| {
        counts.num_inbound_refused == 1
    })
    .await;
}

/// Of the most addresses a message holds, told by a peer the node did not ask, the node takes
/// the one its allowance covers. It keeps the peer, and answers it and others as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn addresses_past_the_allowance_do_not_reach_the_book_or_stop_the_node() {
    let node = spawn_node(quiet_node(0)).await;
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    // Seen an hour ago, so that none is news to forward.
    let last_seen = now_secs() - 3_600;
    let addresses: Vec<SeenAddress> = (0..MAX_ADDRESSES_PER_MESSAGE)
        .map(|index| SeenAddress {
            address: PeerAddress::new(dead_address(u16::try_from(index + 1).unwrap())),
            last_seen,
        })
        .collect();
    write_message(&mut to_node, &Message::Addr(addresses))
        .await
        .unwrap();

    let num_received = u64::try_from(MAX_ADDRESSES_PER_MESSAGE).unwrap();
    let counts = counts_once(&node, "the full message came", |counts| {
        counts.num_addresses_received == num_received && counts.sizes.num_new_addresses > 0
    })
    .await;
    assert_eq!(counts.num_addresses_taken, 1);
    assert_eq!(counts.num_addresses_added, 1);
    assert_eq!(counts.sizes.num_new_addresses, 1);

    let (_from_node_to_other, _other_to_node) = dialing_peer(&node).await;
    assert_eq!(node.num_peers().await.unwrap(), 2);
    // The node may announce its own address to a peer that told it one.
    let nonce = PingNonce(0x5eed);
    write_message(&mut to_node, &Message::Ping(nonce))
        .await
        .unwrap();
    loop {
        match next_message(&mut from_node).await {
            Message::Addr(_) => {}
            message => {
                assert_eq!(message, Message::Pong(nonce));
                break;
            }
        }
    }
}

/// With every inbound slot taken the node refuses the next connection and counts it, keeps
/// serving the peers it has, and still reaches a peer it dials: inbound connections take no
/// outbound slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_inbound_slots_refuse_the_next_and_leave_the_outbound_slot() {
    let node = spawn_node(|config| {
        quiet_node(1)(config);
        config.peer_manager.max_inbound = 2;
    })
    .await;
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    let _second_peer = dialing_peer(&node).await;

    // The connection itself opens, by the system's hand; the node closes it at once.
    let refused = dial(node.local_addr().unwrap(), NETWORK, WAIT).await;
    // The refusal is counted at once, and the sizes are those of the last tick.
    counts_once(
        &node,
        "the connection past the slots was refused",
        |counts| counts.num_inbound_refused == 1 && counts.sizes.num_inbound == 2,
    )
    .await;
    drop(refused);

    let honest_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    node.add_static_peer(honest_listener.local_addr().unwrap())
        .await
        .unwrap();
    let _honest_peer = accept_node(&honest_listener, &node).await;
    let counts = counts_once(&node, "the honest peer holds the outbound slot", |counts| {
        counts.sizes.num_full_relay_outbound == 1
    })
    .await;
    assert_eq!(counts.sizes.num_inbound, 2);
    assert_answers_ping(&mut from_node, &mut to_node).await;
}

/// A peer the node asked answers with addresses nothing listens at and one that a node does.
/// The node reaches the live one, whichever of them its book chooses first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_reaches_the_one_live_address_among_dead_ones() {
    const NUM_DEAD_ADDRESSES: u16 = 20;
    let node = spawn_node(quiet_node(2)).await;
    let teller_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    node.add_static_peer(teller_listener.local_addr().unwrap())
        .await
        .unwrap();
    let (mut from_node, mut teller_to_node) = accept_node(&teller_listener, &node).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);

    // The live one first: an address told after others may find its slot of the book taken.
    let mut addresses = vec![seen_now(live_listener.local_addr().unwrap())];
    addresses.extend((1..=NUM_DEAD_ADDRESSES).map(|port| seen_now(dead_address(port))));
    write_message(&mut teller_to_node, &Message::Addr(addresses))
        .await
        .unwrap();

    let _live_peer = accept_node(&live_listener, &node).await;
    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    counts_once(&node, "the live address answered", |counts| {
        counts.dials_answered == [1, 1, 0, 0] && counts.sizes.num_full_relay_outbound == 2
    })
    .await;
}

/// However many peers tell the address of a host that is no node, the node connects to it
/// once and then leaves it alone, so its peers cannot make it connect there over and over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn address_of_no_node_told_by_several_peers_is_dialed_once() {
    const NUM_TELLERS: u64 = 5;
    let node = spawn_node(quiet_node(2)).await;
    let host = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_address = host.local_addr().unwrap();
    let mut tellers = Vec::new();
    for teller_number in 1..=NUM_TELLERS {
        let (from_node, mut to_node) = dialing_peer(&node).await;
        write_message(&mut to_node, &Message::Addr(vec![seen_now(host_address)]))
            .await
            .unwrap();
        counts_once(&node, "the teller's address came", |counts| {
            counts.num_addresses_received == teller_number
        })
        .await;
        tellers.push((from_node, to_node));
        if teller_number == 1 {
            // The host closes the one connection the node opens to it.
            let (connection, _) = tokio::time::timeout(WAIT, host.accept())
                .await
                .expect("the node did not dial the address it heard of in time")
                .unwrap();
            drop(connection);
            // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
            counts_once(&node, "the dial to the host failed", |counts| {
                counts.dials_failed == [0, 1, 0, 0]
            })
            .await;
        }
    }

    // A fixed wait, to show that nothing more is dialed.
    let dialed_again = tokio::time::timeout(SEVERAL_REFILLS, host.accept()).await;
    assert!(dialed_again.is_err(), "the node dialed the host again");
    assert_eq!(node.discovery_counts().dials_started, [0, 1, 0, 0]);
}

/// A node of a private network that sends no ping and forwards and tests no address within a
/// test, with `max_outbound` outbound slots and none for blocks alone.
fn quiet_node(max_outbound: usize) -> impl FnOnce(&mut ServiceConfig) {
    move |config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = NOT_WITHIN_A_TEST;
        config.feeler_interval = NOT_WITHIN_A_TEST;
        config.peer_manager.max_outbound = max_outbound;
        config.peer_manager.max_blocks_only = 0;
    }
}

fn seen_now(addr: SocketAddr) -> SeenAddress {
    SeenAddress {
        address: PeerAddress::new(addr),
        last_seen: now_secs(),
    }
}

/// An address of localhost at `port`, below the ports the system hands out, where nothing
/// listens.
fn dead_address(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Accepts the node's next connection to `listener` and exchanges handshakes on it.
async fn accept_node(listener: &TcpListener, node: &NodeHandle) -> (FromNode, ToNode) {
    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    exchange_handshakes(from_node, to_node, node.local_addr().unwrap()).await
}

/// The node answers a `Ping` of the peer, and with nothing else before it.
async fn assert_answers_ping(from_node: &mut FromNode, to_node: &mut ToNode) {
    let nonce = PingNonce(0x5eed);
    write_message(to_node, &Message::Ping(nonce)).await.unwrap();
    assert_eq!(next_message(from_node).await, Message::Pong(nonce));
}
