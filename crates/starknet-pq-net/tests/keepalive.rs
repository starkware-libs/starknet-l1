//! Pings over localhost (design §1.4): a node answers a peer's `Ping`, sends its own, and closes
//! the connection of a peer that answers none.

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

use std::io::ErrorKind;
use std::time::{Duration, Instant};

use starknet_pq_net::framing::{FrameError, read_message, write_message};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::dial;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;

use crate::test_config::NETWORK;
use crate::test_peer::{FromNode, NOT_WITHIN_A_TEST, WAIT, dialing_peer, next_message, spawn_node};

/// Ping times short enough for a test to wait out.
const PING_INTERVAL: Duration = Duration::from_millis(200);
const PING_TIMEOUT: Duration = Duration::from_secs(4);
/// How much later than its time the node may send a `Ping` or close a connection: it looks at
/// its pings once a tick, and the test's machine may be busy.
const DELAY_ALLOWED: Duration = Duration::from_secs(1);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_answers_a_ping_with_its_number() {
    let node = spawn_node_with_pings(NOT_WITHIN_A_TEST, NOT_WITHIN_A_TEST).await;
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    for nonce in [PingNonce(7), PingNonce(u64::MAX)] {
        write_message(&mut to_node, &Message::Ping(nonce))
            .await
            .unwrap();
        assert_eq!(next_message(&mut from_node).await, Message::Pong(nonce));
    }
}

/// A peer that answers each `Ping` gets the next one an interval after the one before, with
/// another number, and is still connected when an unanswered first `Ping` would have had it
/// dropped. The lower bound of each `Ping` is timed from before the dial: the node sent the
/// first at least an interval after the connection, and each at least an interval after the
/// one before, so no delay in reading one can fail a node that waited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_pings_a_peer_that_answers_once_an_interval_and_keeps_it() {
    let node = spawn_node_with_pings(PING_INTERVAL, PING_TIMEOUT).await;
    let dialed_at = Instant::now();
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    let (mut nonce, mut pinged_at) = first_ping(&mut from_node, dialed_at).await;
    let mut num_pings = 1;
    // At least once, and until an unanswered first ping would have had the peer dropped.
    loop {
        write_message(&mut to_node, &Message::Pong(nonce))
            .await
            .unwrap();
        let Message::Ping(next_nonce) = next_message(&mut from_node).await else {
            panic!("the node's message after a pong is not a ping");
        };
        let next_pinged_at = Instant::now();
        num_pings += 1;
        assert!(next_nonce != nonce, "two pings carry the number {nonce:?}");
        let pinged_after = next_pinged_at.duration_since(dialed_at);
        assert!(
            pinged_after >= PING_INTERVAL * num_pings,
            "the node sent ping {num_pings} {pinged_after:?} after the dial"
        );
        let since_ping_before = next_pinged_at.duration_since(pinged_at);
        assert!(
            since_ping_before <= PING_INTERVAL + DELAY_ALLOWED,
            "the node sent ping {num_pings} {since_ping_before:?} after the one before"
        );
        nonce = next_nonce;
        pinged_at = next_pinged_at;
        if dialed_at.elapsed() > PING_INTERVAL + PING_TIMEOUT + DELAY_ALLOWED {
            break;
        }
    }
    assert_eq!(node.num_peers().await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_drops_a_peer_that_answers_no_ping_and_keeps_one_that_answers() {
    let node = spawn_node_with_pings(PING_INTERVAL, PING_TIMEOUT).await;
    spawn_answering_peer(&node).await;
    let dialed_at = Instant::now();
    let (mut from_node, _to_node) = dialing_peer(&node).await;
    let (_, pinged_at) = first_ping(&mut from_node, dialed_at).await;
    assert_closed_at_the_timeout(&mut from_node, dialed_at, pinged_at).await;
    assert_eq!(node.num_peers().await.unwrap(), 1);
}

/// A pong of another number answers nothing: the ping still waits, no second one follows,
/// and the peer is dropped when a silent one is. The pong is sent half way through the
/// ping's time, so a node that took it for a sign of life and waited that time again would
/// close too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_drops_a_peer_that_answers_a_ping_with_another_number() {
    let node = spawn_node_with_pings(PING_INTERVAL, PING_TIMEOUT).await;
    spawn_answering_peer(&node).await;
    let dialed_at = Instant::now();
    let (mut from_node, mut to_node) = dialing_peer(&node).await;
    let (nonce, pinged_at) = first_ping(&mut from_node, dialed_at).await;
    // A fixed wait, which times what the test sends and stands for no check: the pong goes
    // out half way through the ping's time. That is more than the delay allowed to the
    // close, so a clock restarted by the pong shows, and it leaves the other half for a wait
    // that runs long before the node closes the connection.
    tokio::time::sleep(PING_TIMEOUT / 2).await;
    write_message(
        &mut to_node,
        &Message::Pong(PingNonce(nonce.0.wrapping_add(1))),
    )
    .await
    .unwrap();
    assert_closed_at_the_timeout(&mut from_node, dialed_at, pinged_at).await;
    assert_eq!(node.num_peers().await.unwrap(), 1);
}

/// Before its handshake a peer gets no `Ping` and no answer: its `Ping` or `Pong` reaches the
/// node, which disconnects a peer whose first message is not a handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_disconnects_a_peer_that_pings_or_pongs_before_its_handshake() {
    for message in [Message::Ping(PingNonce(7)), Message::Pong(PingNonce(7))] {
        // A node for each message: the disconnect scores the peer's address, and a node
        // refuses the next connection from it.
        let node = spawn_node_with_pings(PING_INTERVAL, NOT_WITHIN_A_TEST).await;
        let link = dial(node.local_addr().unwrap(), NETWORK, WAIT)
            .await
            .unwrap();
        let (mut from_node, mut to_node) = tokio::io::split(link.stream);
        assert!(matches!(
            next_message(&mut from_node).await,
            Message::Handshake(_)
        ));
        // A fixed wait, to show that the node pings no peer before its handshake: nothing
        // comes in the time of several pings.
        let read_in_silence =
            tokio::time::timeout(3 * PING_INTERVAL, read_message(&mut from_node)).await;
        assert!(
            read_in_silence.is_err(),
            "the node sent {read_in_silence:?} before the peer's handshake"
        );
        write_message(&mut to_node, &message).await.unwrap();
        assert_closed(&mut from_node).await;
        assert_eq!(node.num_peers().await.unwrap(), 0);
    }
}

/// Reads the node's first `Ping` on a connection dialed after `dialed_at`, and asserts that
/// it came no sooner than [`PING_INTERVAL`] after that. Returns its number and when the test
/// read it.
async fn first_ping(from_node: &mut FromNode, dialed_at: Instant) -> (PingNonce, Instant) {
    let Message::Ping(nonce) = next_message(from_node).await else {
        panic!("the node's first message after its handshake is not a ping");
    };
    let pinged_at = Instant::now();
    let pinged_after = pinged_at.duration_since(dialed_at);
    assert!(
        pinged_after >= PING_INTERVAL,
        "the node sent its first ping {pinged_after:?} after the dial"
    );
    (nonce, pinged_at)
}

/// Asserts that the node sends nothing more and closes the connection when its first `Ping`
/// has waited [`PING_TIMEOUT`]. No sooner: the node sent that `Ping` at least
/// [`PING_INTERVAL`] after `dialed_at`, which is before the connection. No later than
/// [`DELAY_ALLOWED`] past the timeout, from `pinged_at`, when the test read the `Ping`.
async fn assert_closed_at_the_timeout(
    from_node: &mut FromNode,
    dialed_at: Instant,
    pinged_at: Instant,
) {
    assert_closed(from_node).await;
    let open_for = dialed_at.elapsed();
    assert!(
        open_for >= PING_INTERVAL + PING_TIMEOUT,
        "the node closed the connection {open_for:?} after the dial"
    );
    let closed_after = pinged_at.elapsed();
    assert!(
        closed_after <= PING_TIMEOUT + DELAY_ALLOWED,
        "the node closed the connection {closed_after:?} after its ping"
    );
}

/// Asserts that the node sends nothing more and closes the connection.
async fn assert_closed(from_node: &mut FromNode) {
    let end = tokio::time::timeout(WAIT, read_message(from_node))
        .await
        .expect("the node did not close the connection");
    let Err(FrameError::Io(error)) = end else {
        panic!("the node did not close the connection cleanly: {end:?}");
    };
    assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
}

/// A node with these ping times.
async fn spawn_node_with_pings(ping_interval: Duration, ping_timeout: Duration) -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = ping_interval;
        config.ping_timeout = ping_timeout;
    })
    .await
}

/// A peer of `node` that answers every `Ping` with its `Pong`, on a task of its own, until
/// the connection ends. Nothing waits for the task: a test sees a peer that stopped answering
/// in the node's number of peers.
async fn spawn_answering_peer(node: &NodeHandle) {
    let (mut from_node, mut to_node) = dialing_peer(node).await;
    tokio::spawn(async move {
        while let Ok((message, _)) = read_message(&mut from_node).await {
            if let Message::Ping(nonce) = message
                && write_message(&mut to_node, &Message::Pong(nonce))
                    .await
                    .is_err()
            {
                break;
            }
        }
    });
}
