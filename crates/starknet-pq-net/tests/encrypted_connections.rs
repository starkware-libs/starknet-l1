//! What a peer connection shows to whoever sees its bytes, over localhost (design §1.4): two
//! nodes become peers through a relay that records what they send, and the record holds the
//! preamble and nothing of the messages. A node refuses a peer that does not encrypt.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/test_config.rs"]
mod test_config;
#[expect(
    dead_code,
    reason = "this flow dials until the node has a slot, so it does not use the helper that dials once"
)]
#[path = "common/test_peer.rs"]
mod test_peer;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use starknet_pq_ledger_core::Encode;
use starknet_pq_net::framing::{Preamble, write_message, write_preamble};
use starknet_pq_net::service::NodeHandle;
use starknet_pq_net::transport::dial;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::PingNonce;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};

use crate::test_config::NETWORK;
use crate::test_peer::{WAIT, exchange_handshakes, next_message, spawn_node};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_connection_shows_the_preamble_and_none_of_the_handshakes() {
    let dialing_node = spawn_node(|_| {}).await;
    let accepting_node = spawn_node(|_| {}).await;
    // Both nodes send it in their `Handshake`, as their head.
    let genesis_hash = accepting_node.head().await.unwrap().hash.encode();

    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    dialing_node
        .add_static_peer(relay.local_addr().unwrap())
        .await
        .unwrap();
    let (near, _) = tokio::time::timeout(WAIT, relay.accept())
        .await
        .expect("the node did not dial in time")
        .unwrap();
    let far = TcpStream::connect(accepting_node.local_addr().unwrap())
        .await
        .unwrap();
    let (from_dialer, to_dialer) = near.into_split();
    let (from_acceptor, to_acceptor) = far.into_split();
    let dialer_bytes = Arc::new(Mutex::new(Vec::new()));
    let acceptor_bytes = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(record(from_dialer, to_acceptor, Arc::clone(&dialer_bytes)));
    tokio::spawn(record(
        from_acceptor,
        to_dialer,
        Arc::clone(&acceptor_bytes),
    ));

    // Each has taken the other's `Handshake`.
    tokio::time::timeout(WAIT, async {
        while !(has_a_peer_with_a_handshake(&dialing_node)
            && has_a_peer_with_a_handshake(&accepting_node))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the nodes did not exchange handshakes through the relay in time");

    let dialer_bytes = dialer_bytes.lock().unwrap().clone();
    let acceptor_bytes = acceptor_bytes.lock().unwrap().clone();
    let preamble = Preamble { chain_id: NETWORK }.encode();
    assert_eq!(dialer_bytes[..preamble.len()], preamble);
    assert!(!contains(&dialer_bytes[preamble.len()..], &genesis_hash));
    assert!(!contains(&acceptor_bytes, &genesis_hash));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_closes_a_peer_that_does_not_encrypt_and_still_takes_others() {
    let node = spawn_node(|config| config.peer_manager.max_inbound = 1).await;
    let mut plain = TcpStream::connect(node.local_addr().unwrap())
        .await
        .unwrap();
    write_preamble(&mut plain, &Preamble { chain_id: NETWORK })
        .await
        .unwrap();
    write_message(&mut plain, &Message::Ping(PingNonce(1)))
        .await
        .unwrap();
    // A TLS alert at most, then the end: well before the timeout of the key exchange.
    let mut answer = Vec::new();
    let end = tokio::time::timeout(WAIT / 10, plain.read_to_end(&mut answer))
        .await
        .expect("the node did not close the connection");
    assert!(
        end.is_ok() || matches!(&end, Err(error) if error.kind() == io::ErrorKind::ConnectionReset),
        "{end:?}"
    );
    assert!(answer.len() <= 7, "more than an alert: {answer:?}");

    // The one inbound slot is freed, a moment after the connection closes. Until then the node
    // closes a new connection before any key exchange.
    let node_address = node.local_addr().unwrap();
    let deadline = Instant::now() + WAIT;
    let link = loop {
        match dial(node_address, NETWORK, WAIT).await {
            Ok(link) => break link,
            Err(error) => assert!(
                Instant::now() < deadline,
                "the node did not free the inbound slot; the last dial: {error}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let (from_node, to_node) = tokio::io::split(link.stream);
    let (mut from_node, mut to_node) = exchange_handshakes(from_node, to_node, node_address).await;
    write_message(&mut to_node, &Message::Ping(PingNonce(2)))
        .await
        .unwrap();
    loop {
        match next_message(&mut from_node).await {
            Message::GetAddr | Message::Addr(_) => {}
            answer => {
                assert_eq!(answer, Message::Pong(PingNonce(2)));
                break;
            }
        }
    }
}

/// Passes on what `from` sends to `to`, and keeps a copy in `recorded` first.
async fn record(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, recorded: Arc<Mutex<Vec<u8>>>) {
    let mut buffer = [0; 4096];
    while let Ok(num_read @ 1..) = from.read(&mut buffer).await {
        recorded
            .lock()
            .unwrap()
            .extend_from_slice(&buffer[..num_read]);
        if to.write_all(&buffer[..num_read]).await.is_err() {
            return;
        }
    }
}

/// Whether the node received a peer's `Handshake`.
fn has_a_peer_with_a_handshake(node: &NodeHandle) -> bool {
    let handshake = Message::KIND_NAMES
        .iter()
        .position(|kind_name| *kind_name == "Handshake")
        .unwrap();
    node.message_stats()[handshake].num_received > 0
}

fn contains(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}
