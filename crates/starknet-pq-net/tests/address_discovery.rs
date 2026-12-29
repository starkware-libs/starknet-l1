//! Discovery over localhost (design §1.1, §1.5): a node dials a node it heard of from a peer,
//! dials one for blocks alone, and tests an address it heard of with a feeler connection.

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
use std::time::{Duration, Instant};

use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::connection_summary::{ConnectionKind, ConnectionSummary};
use starknet_pq_net::discovery_stats::{DialKind, DiscoverySizes};
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::accept_peer;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::{TcpListener, TcpStream};

use crate::discovery_figures::counts_once;
use crate::test_config::NETWORK;
use crate::test_peer::{
    NOT_WITHIN_A_TEST, WAIT, answer_handshake, dialing_peer, exchange_handshakes, next_message,
    spawn_node,
};

/// Two nodes that each know only a hub find each other through it. The hub has no outbound
/// slot and the listener one, which its connection to the hub holds, so neither dials an
/// address it hears of; the discoverer learns the listener's address from the hub, which the
/// listener announced itself to, and dials it. Every node ends with exactly the two others as
/// peers. (On one machine every node shares a host, so a node that could dial would dial
/// back the peers that dialed it: a private network takes only the same address for the
/// same peer.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_dials_a_node_it_heard_of_from_their_common_peer() {
    let hub = spawn_private_node(0).await;
    let listener = spawn_private_node(1).await;
    let discoverer = spawn_private_node(8).await;
    let hub_address = hub.local_addr().unwrap();
    listener.add_static_peer(hub_address).await.unwrap();
    discoverer.add_static_peer(hub_address).await.unwrap();

    let nodes = [
        ("hub", &hub),
        ("listener", &listener),
        ("discoverer", &discoverer),
    ];
    let deadline = Instant::now() + WAIT;
    loop {
        let mut nums_of_peers = Vec::new();
        for (name, node) in nodes {
            nums_of_peers.push((name, node.num_peers().await.unwrap()));
        }
        // A connection counts as a peer before its handshake, so the discoverer must also
        // hold the listener as a peer whose handshake it took.
        let discovered_peers = discoverer.pool_peers().await.unwrap();
        let has_discovered = discovered_peers
            .iter()
            .any(|(_, addr)| *addr == listener.local_addr().unwrap());
        if has_discovered && nums_of_peers.iter().all(|(_, num_peers)| *num_peers == 2) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the nodes did not all reach two peers in time: {nums_of_peers:?}, and the \
             discoverer's handshaken peers are {discovered_peers:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A node with no free outbound slot tests an address it hears of with a feeler connection:
/// it dials the address, closes the connection once the peer's handshake is taken, having
/// asked it for no addresses, and does not test the address again, which is in the tried
/// table now and no longer in the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_tests_an_address_it_heard_of_and_closes_the_connection() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 0;
        config.feeler_interval = Duration::ZERO;
    })
    .await;
    let node_address = node.local_addr().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let heard_of = SeenAddress {
        address: PeerAddress::new(listener.local_addr().unwrap()),
        last_seen: now_secs(),
    };
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(&node).await;
    write_message(&mut teller_to_node, &Message::Addr(vec![heard_of]))
        .await
        .unwrap();

    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the address it heard of in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    let (mut from_node, _to_node) = exchange_handshakes(from_node, to_node, node_address).await;
    let closed = tokio::time::timeout(WAIT, async {
        while let Ok((message, _)) = read_message(&mut from_node).await {
            assert!(
                !matches!(message, Message::GetAddr),
                "the node asked the address it tests for addresses"
            );
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "the node kept the connection to the address it tested"
    );

    // A fixed wait, to show that something does not happen: a feeler is due every tick of 20
    // ms, and the node dialed the address within a tick or two of hearing of it.
    let dialed_again = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
    assert!(
        dialed_again.is_err(),
        "the node tested again an address that answered"
    );

    // The node's figures say the same: one address heard of, taken and added, one feeler
    // that answered, and the address in the tried table. The sizes are those of the last
    // tick, and many ticks passed in the wait above.
    let counts = node.discovery_counts();
    assert_eq!(
        (
            counts.num_addresses_received,
            counts.num_addresses_taken,
            counts.num_addresses_added
        ),
        (1, 1, 1)
    );
    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    assert_eq!(counts.dials_started, [0, 0, 0, 1]);
    assert_eq!(counts.dials_answered, [0, 0, 0, 1]);
    assert_eq!(counts.dials_failed, [0, 0, 0, 0]);
    assert_eq!(counts.num_inbound_refused, 0);
    assert_eq!(
        counts.sizes,
        DiscoverySizes {
            num_new_addresses: 0,
            num_tried_addresses: 1,
            num_waiting_addresses: 0,
            // The peer that told the address.
            num_inbound: 1,
            num_full_relay_outbound: 0,
            num_blocks_only_outbound: 0,
        }
    );
}

/// A node counts a dial of an address of its book that nothing answers at as started and as
/// failed, and does not dial the address again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_counts_a_dial_from_the_book_that_fails() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 1;
        config.peer_manager.max_blocks_only = 0;
    })
    .await;
    // An address nothing listens at: the listener that had it is gone.
    let unanswered = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let heard_of = SeenAddress {
        address: PeerAddress::new(unanswered),
        last_seen: now_secs(),
    };
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(&node).await;
    write_message(&mut teller_to_node, &Message::Addr(vec![heard_of]))
        .await
        .unwrap();

    // In the order of `DialKind::ALL`: given, full relay, blocks only, feeler.
    let counts = counts_once(&node, "the dial failed", |counts| {
        counts.dials_failed == [0, 1, 0, 0]
    })
    .await;
    assert_eq!(counts.dials_started, [0, 1, 0, 0]);
    assert_eq!(counts.dials_answered, [0, 0, 0, 0]);
}

/// An address told by one peer after another is added to the book once, though most reports
/// give it one more slot there: each from a peer of another group does with a chance of one
/// half or less.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_counts_an_address_told_by_many_peers_as_added_once() {
    const NUM_TELLERS: u64 = 8;
    let node = spawn_private_node(0).await;
    let heard_of = SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], 9000))),
        last_seen: now_secs(),
    };
    let mut tellers = Vec::new();
    for _ in 0..NUM_TELLERS {
        let (from_node, mut to_node) = dialing_peer(&node).await;
        write_message(&mut to_node, &Message::Addr(vec![heard_of]))
            .await
            .unwrap();
        tellers.push((from_node, to_node));
    }

    let counts = counts_once(&node, "every teller's address came", |counts| {
        counts.num_addresses_received == NUM_TELLERS
    })
    .await;
    assert_eq!(counts.num_addresses_taken, NUM_TELLERS);
    assert_eq!(counts.num_addresses_added, 1);
}

/// A connection that says nothing holds an inbound slot, so the node lists it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_lists_an_accepted_connection_that_has_sent_nothing() {
    let node = spawn_private_node(0).await;
    let silent_connection = TcpStream::connect(node.local_addr().unwrap())
        .await
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let connections = loop {
        let connections = node.connections().await.unwrap();
        if !connections.is_empty() {
            break connections;
        }
        assert!(
            Instant::now() < deadline,
            "the node did not list the connection in time"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        connections,
        [ConnectionSummary {
            addr: silent_connection.local_addr().unwrap(),
            kind: ConnectionKind::Inbound,
            is_handshaken: false,
        }]
    );
}

/// A node whose only free outbound slot is one for blocks alone dials an address it hears of
/// into it: its handshake asks for no transaction announcements, it asks the peer for no
/// addresses, and it takes none the peer tells, so a peer that asks the node for addresses
/// afterwards is told the one the node dialed and not the one that peer told.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_dials_an_address_for_blocks_alone_and_exchanges_no_addresses_with_it() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.peer_manager.max_outbound = 0;
        config.peer_manager.max_blocks_only = 1;
    })
    .await;
    let node_address = node.local_addr().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let heard_of = PeerAddress::new(listener.local_addr().unwrap());
    let now = now_secs();
    let (_from_node_to_teller, mut teller_to_node) = dialing_peer(&node).await;
    let told = Message::Addr(vec![SeenAddress {
        address: heard_of,
        last_seen: now,
    }]);
    write_message(&mut teller_to_node, &told).await.unwrap();

    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial the address it heard of in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    let (node_handshake, mut from_node, mut to_node) =
        answer_handshake(from_node, to_node, node_address).await;
    assert!(
        !node_handshake.relay_txs,
        "the node asked a peer it dialed for blocks alone for transaction announcements"
    );
    // The node's next message is the answer to a `Ping`: it sent no `GetAddr` before it.
    let tells_unasked = Message::Addr(vec![SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([127, 0, 0, 1], 1))),
        last_seen: now,
    }]);
    write_message(&mut to_node, &tells_unasked).await.unwrap();
    let nonce = PingNonce(0x5eed);
    write_message(&mut to_node, &Message::Ping(nonce))
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Pong(nonce));

    // The node lists both connections, in the order they were made, each for what it is.
    let connections = node.connections().await.unwrap();
    let [teller_connection, dialed_connection] = connections[..] else {
        panic!("not two connections: {connections:?}");
    };
    assert_eq!(teller_connection.kind, ConnectionKind::Inbound);
    assert!(teller_connection.is_handshaken);
    assert_eq!(
        dialed_connection,
        ConnectionSummary {
            addr: heard_of.socket_addr(),
            kind: ConnectionKind::Outbound(DialKind::BlocksOnly),
            is_handshaken: true,
        }
    );

    let (mut from_node_to_asker, mut asker_to_node) = dialing_peer(&node).await;
    write_message(&mut asker_to_node, &Message::GetAddr)
        .await
        .unwrap();
    let Message::Addr(shared) = next_message(&mut from_node_to_asker).await else {
        panic!("the node's answer to a `GetAddr` is not an `Addr`");
    };
    let shared_addresses: Vec<PeerAddress> = shared.iter().map(|seen| seen.address).collect();
    assert_eq!(shared_addresses, [heard_of]);
}

/// A node of a private network with `max_outbound` outbound slots and none for blocks alone,
/// which forwards and announces addresses at once and sends no ping within a test.
async fn spawn_private_node(max_outbound: usize) -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = Duration::from_millis(20);
        config.peer_manager.max_outbound = max_outbound;
        config.peer_manager.max_blocks_only = 0;
    })
    .await
}
