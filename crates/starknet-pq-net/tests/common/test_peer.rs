//! A node on localhost and a peer of it that a test drives by hand, message by message.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::PeerAddress;
use starknet_pq_net::encrypted_stream::EncryptedStream;
use starknet_pq_net::framing::{read_message, write_message};
use starknet_pq_net::service::{NodeHandle, ServiceConfig, start};
use starknet_pq_net::transport::dial;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::{Handshake, Message};
use starknet_pq_p2p::node::Node;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::MemoryStorage;
use starknet_pq_p2p::transaction::Amount;
use starknet_pq_p2p::units::{ConnectionNonce, ProtocolVersion};
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::task::JoinHandle;

use crate::test_config::{NETWORK, default_node_config};

/// The two ends of a peer's connection to the node, which carry the messages encrypted.
pub(super) type FromNode = ReadHalf<EncryptedStream>;
pub(super) type ToNode = WriteHalf<EncryptedStream>;

/// How long a test waits for the node to do what it expects.
pub(super) const WAIT: Duration = Duration::from_secs(20);
/// A time no test runs for: a timer set to it does not fire within one.
pub(super) const NOT_WITHIN_A_TEST: Duration = Duration::from_secs(3_600);

/// A node on a free port of localhost, with the service's default configuration as
/// `configure` changes it.
pub(super) async fn spawn_node(configure: impl FnOnce(&mut ServiceConfig)) -> NodeHandle {
    let (handle, _task) = spawn_node_with_task(configure).await;
    handle
}

/// [`spawn_node`], with the task of the node's service, which ends when the service has
/// stopped.
pub(super) async fn spawn_node_with_task(
    configure: impl FnOnce(&mut ServiceConfig),
) -> (NodeHandle, JoinHandle<()>) {
    try_spawn_node(configure).await.unwrap()
}

/// [`spawn_node_with_task`], or why the service did not start.
pub(super) async fn try_spawn_node(
    configure: impl FnOnce(&mut ServiceConfig),
) -> io::Result<(NodeHandle, JoinHandle<()>)> {
    // No handshake deadline within a test, so that a connection the node closes is closed
    // for what the test did.
    try_spawn_node_with_handshake_deadline(NOT_WITHIN_A_TEST, configure).await
}

/// [`try_spawn_node`], with a node that disconnects a peer whose handshake has not arrived
/// `handshake_deadline`, in whole seconds, after its connection.
pub(super) async fn try_spawn_node_with_handshake_deadline(
    handshake_deadline: Duration,
    configure: impl FnOnce(&mut ServiceConfig),
) -> io::Result<(NodeHandle, JoinHandle<()>)> {
    let rules = FixedTargetRules {
        target: CompactTarget::EASIEST,
        reward: Amount(1),
    };
    let mut node_config = default_node_config();
    node_config.request_timeout_secs = handshake_deadline.as_secs();
    let node = Node::new(node_config, MemoryStorage::new(), rules, now_secs()).unwrap();
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut config = ServiceConfig::new(NETWORK, Some(listen));
    config.tick_interval = Duration::from_millis(20);
    configure(&mut config);
    start(node, config).await
}

/// A peer that dials `node`, with the handshakes exchanged.
pub(super) async fn dialing_peer(node: &NodeHandle) -> (FromNode, ToNode) {
    let node_address = node.local_addr().unwrap();
    let link = dial(node_address, NETWORK, WAIT).await.unwrap();
    let (from_node, to_node) = tokio::io::split(link.stream);
    exchange_handshakes(from_node, to_node, node_address).await
}

/// Reads the node's handshake and answers it with one of the same head, which tells the node
/// that the peer sees it at `node_address`.
pub(super) async fn exchange_handshakes(
    from_node: FromNode,
    to_node: ToNode,
    node_address: SocketAddr,
) -> (FromNode, ToNode) {
    let (_, from_node, to_node) = answer_handshake(from_node, to_node, node_address).await;
    (from_node, to_node)
}

/// [`exchange_handshakes`], which also returns the node's handshake.
pub(super) async fn answer_handshake(
    mut from_node: FromNode,
    mut to_node: ToNode,
    node_address: SocketAddr,
) -> (Handshake, FromNode, ToNode) {
    let Message::Handshake(node_handshake) = next_message(&mut from_node).await else {
        panic!("the node's first message is not its handshake");
    };
    let handshake = Message::Handshake(Handshake {
        version: ProtocolVersion::V1,
        chain_id: NETWORK,
        relay_txs: false,
        head: node_handshake.head,
        work: Work::default(),
        nonce: ConnectionNonce(1),
        observed_address: PeerAddress::new(node_address),
    });
    write_message(&mut to_node, &handshake).await.unwrap();
    (node_handshake, from_node, to_node)
}

/// The next message the node sends, within [`WAIT`].
pub(super) async fn next_message(from_node: &mut FromNode) -> Message {
    let (message, _) = tokio::time::timeout(WAIT, read_message(from_node))
        .await
        .expect("no message from the node in time")
        .expect("the node closed the connection");
    message
}
