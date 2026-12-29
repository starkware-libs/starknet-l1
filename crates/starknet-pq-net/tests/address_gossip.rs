//! Address gossip over localhost (design §1.5): a node asks the peers it dials for addresses,
//! records what its peers tell it, tells a peer that dials it and asks, forwards news of an
//! address to other peers, and announces its own address as a peer sees it.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/test_config.rs"]
mod test_config;
#[path = "common/test_peer.rs"]
mod test_peer;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::{accept_peer, dial};
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::net::TcpListener;

use crate::test_config::NETWORK;
use crate::test_peer::{
    FromNode, NOT_WITHIN_A_TEST, ToNode, WAIT, dialing_peer, exchange_handshakes, next_message,
    spawn_node,
};

/// How long the node ages an address a peer relays to it (design §1.5).
const TWO_HOURS_SECS: u64 = 2 * 60 * 60;
/// An address last seen this long ago is no news to forward (design §1.5).
const TEN_MINUTES_SECS: u64 = 10 * 60;
/// The mean wait of a test's node between two `Addr`s of forwarded addresses to one peer.
const FORWARD_INTERVAL: Duration = Duration::from_millis(20);
/// A mean wait between two announcements of a node's own address under which no second one
/// comes within a test: the shortest wait the node draws is the mean times the logarithm of 2
/// over 2^32, here nearly 3 seconds, longer than the silence a test waits for.
const NO_SECOND_ANNOUNCEMENT: Duration = Duration::from_secs(1 << 34);
/// An address no policy takes. A peer whose handshake carries it tells the node nothing of
/// where it is seen, so the node announces no address to it.
const NO_ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_asks_a_peer_it_dials_and_does_not_answer_it() {
    let node = spawn_node_with_policy(AddressPolicy::PrivateNetwork).await;
    let (mut from_node, mut to_node) = dialed_peer(&node).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);

    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node, &mut to_node).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_tells_a_peer_that_asks_the_address_another_told_it_once() {
    let node = spawn_node_with_policy(AddressPolicy::PrivateNetwork).await;
    let (mut from_node, mut to_node) = dialed_peer(&node).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    let told = seen_address(1, now_secs());
    write_message(&mut to_node, &Message::Addr(vec![told]))
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node, &mut to_node).await;

    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    // A relayed address is aged by the penalty.
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![SeenAddress {
            address: told.address,
            last_seen: told.last_seen - TWO_HOURS_SECS,
        }])
    );
    // The peer's second question gets no answer.
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node, &mut to_node).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_takes_one_address_from_a_peer_it_did_not_ask() {
    let node = spawn_node_with_policy(AddressPolicy::PrivateNetwork).await;
    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    let now = now_secs();
    let told = vec![seen_address(1, now), seen_address(2, now)];
    write_message(&mut to_node, &Message::Addr(told.clone()))
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node, &mut to_node).await;

    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![SeenAddress {
            address: told[0].address,
            last_seen: now - TWO_HOURS_SECS,
        }])
    );
}

/// On the internet a node tells at most 23% of its book, rounded down, and an address the
/// internet does not route never enters that book: of the 8 routed addresses it was told the
/// node tells 1, where a book that also held the unrouted one would tell 2 of 9, and an empty
/// one none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_on_the_internet_tells_a_share_of_the_routed_addresses_it_was_told() {
    let node = spawn_node_with_policy(AddressPolicy::Internet).await;
    let (mut from_node_to_source, mut source_to_node) = dialed_peer(&node).await;
    assert_eq!(
        next_message(&mut from_node_to_source).await,
        Message::GetAddr
    );
    let last_seen = now_secs();
    // Each in a group of its own, so that the book spreads them over its buckets and no two
    // meet in one slot.
    let routed_addresses: Vec<PeerAddress> = (1..=8)
        .map(|group| PeerAddress::new(SocketAddr::from(([8, group, 0, 1], 9000))))
        .collect();
    let unrouted_address = PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], 9000)));
    let told_addresses = routed_addresses
        .iter()
        .copied()
        .chain([unrouted_address])
        .map(|address| SeenAddress { address, last_seen })
        .collect();
    write_message(&mut source_to_node, &Message::Addr(told_addresses))
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node_to_source, &mut source_to_node).await;

    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    let Message::Addr(shared_addresses) = next_message(&mut from_node).await else {
        panic!("the node's answer to a question for addresses is not addresses");
    };
    let [shared] = shared_addresses.as_slice() else {
        panic!("the node told {shared_addresses:?}, not one address");
    };
    assert!(
        routed_addresses.contains(&shared.address),
        "the node told {shared:?}, which is none of the routed addresses"
    );
    assert_eq!(shared.last_seen, last_seen - TWO_HOURS_SECS);
}

/// The node forwards an address to two peers. Of four here, the one that told it and the
/// one that sent no message about addresses get nothing, so the other two get it, with the
/// time it was told with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_forwards_news_to_its_other_peers_that_asked_and_not_back() {
    let node = spawn_forwarding_node().await;
    let (mut from_node_to_source, mut source_to_node) = quiet_dialing_peer(&node).await;
    let (mut from_node_to_silent, _silent_to_node) = quiet_dialing_peer(&node).await;
    let mut asking_peers = Vec::new();
    for _ in 0..2 {
        let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
        write_message(&mut to_node, &Message::GetAddr)
            .await
            .unwrap();
        assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));
        asking_peers.push((from_node, to_node));
    }

    let news = seen_address(1, now_secs());
    write_message(&mut source_to_node, &Message::Addr(vec![news]))
        .await
        .unwrap();
    for (from_node, _to_node) in &mut asking_peers {
        assert_eq!(next_message(from_node).await, Message::Addr(vec![news]));
    }
    tokio::join!(
        assert_nothing_forwarded(&mut from_node_to_source),
        assert_nothing_forwarded(&mut from_node_to_silent),
    );
}

/// The peer that is told gets exactly the fresh address: the one last seen ten minutes ago,
/// which the node heard first, is in no `Addr` before it or with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_forwards_no_address_last_seen_ten_minutes_ago() {
    let node = spawn_forwarding_node().await;
    let (mut from_node_to_source, mut source_to_node) = answering_dialed_peer(&node, vec![]).await;
    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));

    let now = now_secs();
    let old_news = seen_address(1, now - TEN_MINUTES_SECS);
    let news = seen_address(2, now);
    for told in [old_news, news] {
        write_message(&mut source_to_node, &Message::Addr(vec![told]))
            .await
            .unwrap();
    }
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![news])
    );
    assert_nothing_forwarded(&mut from_node_to_source).await;
}

/// The peer that is told gets exactly the address of the second `Addr`: the first is the
/// answer to the node's question, which is in no `Addr` before it or with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_forwards_no_address_of_the_answer_to_its_question() {
    let node = spawn_forwarding_node().await;
    // The peer asks while the book is empty, so it knows no address the source tells.
    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));

    let now = now_secs();
    let (_from_node_to_source, mut source_to_node) =
        answering_dialed_peer(&node, vec![seen_address(1, now)]).await;
    let news = seen_address(2, now);
    write_message(&mut source_to_node, &Message::Addr(vec![news]))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![news])
    );
}

/// A peer knows every address of an `Addr` it sent, also one past its allowance that the node
/// did not take: when another peer tells the node that address, it is forwarded to the third
/// peer and not to the one that named it first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_forwards_no_address_to_a_peer_that_told_it_past_its_allowance() {
    let node = spawn_forwarding_node().await;
    let now = now_secs();
    let (taken, not_taken) = (seen_address(1, now), seen_address(2, now));
    // A peer that dialed the node may tell one address unasked.
    let (mut from_node_to_teller, mut teller_to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut teller_to_node, &Message::Addr(vec![taken, not_taken]))
        .await
        .unwrap();
    assert_nothing_before_the_pong(&mut from_node_to_teller, &mut teller_to_node).await;
    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    // The node took the first address alone, and tells it aged.
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![SeenAddress {
            address: taken.address,
            last_seen: taken.last_seen - TWO_HOURS_SECS,
        }])
    );

    let (_from_node_to_source, mut source_to_node) = answering_dialed_peer(&node, vec![]).await;
    write_message(&mut source_to_node, &Message::Addr(vec![not_taken]))
        .await
        .unwrap();
    assert_eq!(
        next_message(&mut from_node).await,
        Message::Addr(vec![not_taken])
    );
    assert_nothing_forwarded(&mut from_node_to_teller).await;
}

/// A peer that dialed the node sees the address the node listens at. The node announces it
/// once the peer has asked for addresses, and not before, with the time of the announcement,
/// and not again within the interval between announcements.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_announces_the_address_a_peer_that_dialed_it_sees_once_the_peer_asks() {
    let node = spawn_forwarding_node().await;
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    assert_nothing_forwarded(&mut from_node).await;

    // After the connection and the wait: the time is the announcement's, not the handshake's.
    let earliest_announcement = now_secs();
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));
    let announced = next_single_address(&mut from_node).await;
    assert_eq!(
        announced.address,
        PeerAddress::new(node.local_addr().unwrap())
    );
    assert!(
        (earliest_announcement..=now_secs()).contains(&announced.last_seen),
        "the node announced its address as last seen at {}",
        announced.last_seen
    );
    assert_nothing_forwarded(&mut from_node).await;
}

/// A peer the node dialed sees the port the node dialed from, at which nothing listens: the
/// node announces the IP the peer sees at the port it listens at. The test's node listens on
/// a loopback address, so the peer sees it at one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_announces_to_a_peer_it_dialed_the_ip_the_peer_sees_at_its_listening_port() {
    let node = spawn_forwarding_node().await;
    let seen_at: SocketAddr = "127.1.2.3:4444".parse().unwrap();
    let (mut from_node, _to_node) = dialed_peer_that_sees(&node, seen_at).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    let announced = next_single_address(&mut from_node).await;
    let listening_port = node.local_addr().unwrap().port();
    assert_eq!(
        announced.address,
        PeerAddress::new(SocketAddr::new(seen_at.ip(), listening_port))
    );
}

/// What one peer says it sees the node at is announced to that peer alone: another peer is
/// announced the address it sees itself, and nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_announces_to_a_peer_only_the_address_that_peer_sees() {
    let node = spawn_forwarding_node().await;
    let seen_at: SocketAddr = "127.1.2.3:4444".parse().unwrap();
    let listening_port = node.local_addr().unwrap().port();
    let (mut from_node_to_dialed, _dialed_to_node) = dialed_peer_that_sees(&node, seen_at).await;
    assert_eq!(
        next_message(&mut from_node_to_dialed).await,
        Message::GetAddr
    );
    assert_eq!(
        next_single_address(&mut from_node_to_dialed).await.address,
        PeerAddress::new(SocketAddr::new(seen_at.ip(), listening_port))
    );

    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));
    assert_eq!(
        next_single_address(&mut from_node).await.address,
        PeerAddress::new(node.local_addr().unwrap())
    );
    assert_nothing_forwarded(&mut from_node).await;
    let counts = node.discovery_counts();
    assert_eq!(counts.num_self_announcements, 2);
    assert_eq!(counts.num_addresses_sent, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_announces_the_same_address_to_a_peer_a_second_time() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = FORWARD_INTERVAL;
        config.self_announcement_interval = FORWARD_INTERVAL;
    })
    .await;
    let (mut from_node, _to_node) =
        dialed_peer_that_sees(&node, "127.1.2.3:4444".parse().unwrap()).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    let first_announced = next_single_address(&mut from_node).await;
    let again_announced = next_single_address(&mut from_node).await;
    assert_eq!(again_announced.address, first_announced.address);
}

/// On the internet a node announces no address that the internet does not route: the peer
/// sees it on the loopback address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_announces_no_address_its_policy_refuses() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_forward_interval = FORWARD_INTERVAL;
    })
    .await;
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));
    assert_nothing_forwarded(&mut from_node).await;
}

/// A node that does not listen has no address a peer could dial: it announces none to a peer
/// it dialed, whatever address that peer sees it at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_that_does_not_listen_announces_no_address() {
    let node = spawn_node(|config| {
        config.listen = None;
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = FORWARD_INTERVAL;
    })
    .await;
    let seen_at: SocketAddr = "127.1.2.3:4444".parse().unwrap();
    let (mut from_node, _to_node) = dialed_peer_that_sees(&node, seen_at).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    assert_nothing_forwarded(&mut from_node).await;
}

/// The node's handshake tells a peer the address the node sees it at (design §2.1): for a
/// peer that dialed the node the address it dialed from, and for a peer the node dialed the
/// address the node dialed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_s_handshake_tells_a_peer_the_address_the_node_sees_it_at() {
    let node = spawn_forwarding_node().await;

    let link = dial(node.local_addr().unwrap(), NETWORK, WAIT)
        .await
        .unwrap();
    let dialed_from = link.stream.get_ref().0.local_addr().unwrap();
    let (mut from_node, _to_node) = tokio::io::split(link.stream);
    let Message::Handshake(handshake) = next_message(&mut from_node).await else {
        panic!("the node's first message to a peer that dialed it is not its handshake");
    };
    assert_eq!(handshake.observed_address, PeerAddress::new(dialed_from));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listening_at = listener.local_addr().unwrap();
    node.add_static_peer(listening_at).await.unwrap();
    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (mut from_node, _to_node) = tokio::io::split(link.stream);
    let Message::Handshake(handshake) = next_message(&mut from_node).await else {
        panic!("the node's first message to a peer it dialed is not its handshake");
    };
    assert_eq!(handshake.observed_address, PeerAddress::new(listening_at));
}

/// A node with no address to announce to a peer, which sees it at none, does not forget what
/// that peer knows when an announcement is due, here at every tick: an address the peer was
/// forwarded is not forwarded to it again. The second address shows that ticks passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_with_no_address_to_announce_keeps_what_the_peer_knows() {
    let node = spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = FORWARD_INTERVAL;
        config.self_announcement_interval = Duration::ZERO;
    })
    .await;
    let (mut from_node, mut to_node) = quiet_dialing_peer(&node).await;
    write_message(&mut to_node, &Message::GetAddr)
        .await
        .unwrap();
    assert_eq!(next_message(&mut from_node).await, Message::Addr(vec![]));
    let (_from_node_to_source, mut source_to_node) = answering_dialed_peer(&node, vec![]).await;

    let now = now_secs();
    for host in [1, 2] {
        let news = seen_address(host, now);
        write_message(&mut source_to_node, &Message::Addr(vec![news]))
            .await
            .unwrap();
        assert_eq!(
            next_message(&mut from_node).await,
            Message::Addr(vec![news])
        );
    }
    write_message(
        &mut source_to_node,
        &Message::Addr(vec![seen_address(1, now)]),
    )
    .await
    .unwrap();
    assert_nothing_forwarded(&mut from_node).await;
}

/// The one address of the node's next message, which is an `Addr`.
async fn next_single_address(from_node: &mut FromNode) -> SeenAddress {
    let Message::Addr(addresses) = next_message(from_node).await else {
        panic!("the node's next message is not addresses");
    };
    let [seen] = addresses.as_slice() else {
        panic!("the node told {addresses:?}, not one address");
    };
    *seen
}

/// Asserts that the node sends nothing for longer than any wait before an `Addr` of forwarded
/// addresses. A fixed wait, to show that nothing was forwarded: the longest wait the node
/// draws is 65 times the natural logarithm of 2, about 45 times its mean of
/// [`FORWARD_INTERVAL`], and the node sends within one tick of it, which a test's node has
/// every 20 ms.
async fn assert_nothing_forwarded(from_node: &mut FromNode) {
    let read_in_silence =
        tokio::time::timeout(FORWARD_INTERVAL * 50, read_message(from_node)).await;
    assert!(
        read_in_silence.is_err(),
        "the node sent {read_in_silence:?} to a peer it forwards nothing to"
    );
}

/// Sends the node a `Ping` and asserts that its `Pong` is the next message from the node: the
/// node handled what the peer sent before the `Ping`, and answered none of it.
async fn assert_nothing_before_the_pong(from_node: &mut FromNode, to_node: &mut ToNode) {
    let nonce = PingNonce(0x5eed);
    write_message(to_node, &Message::Ping(nonce)).await.unwrap();
    assert_eq!(next_message(from_node).await, Message::Pong(nonce));
}

/// The address `10.0.0.<host>:9000`, last seen at `last_seen`.
fn seen_address(host: u8, last_seen: u64) -> SeenAddress {
    SeenAddress {
        address: PeerAddress::new(SocketAddr::from(([10, 0, 0, host], 9000))),
        last_seen,
    }
}

/// A node of this address policy that sends no ping within a test.
async fn spawn_node_with_policy(address_policy: AddressPolicy) -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = address_policy;
    })
    .await
}

/// A node of a private network that forwards addresses every [`FORWARD_INTERVAL`] in the
/// mean and sends no ping within a test.
async fn spawn_forwarding_node() -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = FORWARD_INTERVAL;
        config.self_announcement_interval = NO_SECOND_ANNOUNCEMENT;
    })
    .await
}

/// A peer that `node` dials, which has answered the node's `GetAddr` with `answer`.
async fn answering_dialed_peer(node: &NodeHandle, answer: Vec<SeenAddress>) -> (FromNode, ToNode) {
    let (mut from_node, mut to_node) = dialed_peer(node).await;
    assert_eq!(next_message(&mut from_node).await, Message::GetAddr);
    write_message(&mut to_node, &Message::Addr(answer))
        .await
        .unwrap();
    (from_node, to_node)
}

/// A peer that dials `node` and tells it no address to announce, with the handshakes
/// exchanged.
async fn quiet_dialing_peer(node: &NodeHandle) -> (FromNode, ToNode) {
    let link = dial(node.local_addr().unwrap(), NETWORK, WAIT)
        .await
        .unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    exchange_handshakes(from_node, to_node, NO_ADDRESS).await
}

/// A peer that `node` dials and that tells it no address to announce, with the handshakes
/// exchanged.
async fn dialed_peer(node: &NodeHandle) -> (FromNode, ToNode) {
    dialed_peer_that_sees(node, NO_ADDRESS).await
}

/// A peer that `node` dials and that says it sees the node at `node_address`, with the
/// handshakes exchanged.
async fn dialed_peer_that_sees(node: &NodeHandle, node_address: SocketAddr) -> (FromNode, ToNode) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    node.add_static_peer(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, addr) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("the node did not dial in time")
        .unwrap();
    let link = accept_peer(stream, addr, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    exchange_handshakes(from_node, to_node, node_address).await
}
