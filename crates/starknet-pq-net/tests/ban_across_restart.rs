//! A ban outlives a restart (design §4.8, §5.3 E9 step 4): a node started on a storage
//! that holds a ban does not dial the banned address while the ban lasts, even when the
//! address is one of its configured peers, and refuses a connection from it at accept.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/test_config.rs"]
mod test_config;

use starknet_pq_pow::compact_target::CompactTarget;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use starknet_pq_ledger_core::Amount;
use starknet_pq_net::service::{NodeHandle, ServiceConfig, start};
use starknet_pq_net::transport::NoSessionAuth;
use starknet_pq_p2p::node::Node;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{MemoryStorage, Storage, WriteOp};
use starknet_pq_pow::aux_pow::ChainId;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use crate::test_config::{BAN_DURATION_SECS, NETWORK, default_node_config};

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// How often the service looks for addresses to dial.
const TICK_INTERVAL: Duration = Duration::from_millis(20);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
}

/// Starts a node on a storage in which localhost was banned at `banned_at`, as a node that
/// banned it and was then restarted.
async fn start_with_localhost_banned_at(banned_at: u64) -> NodeHandle {
    start_listening_with_localhost_banned_at(banned_at, None).await
}

/// [`start_with_localhost_banned_at`], accepting peers on `listen`.
async fn start_listening_with_localhost_banned_at(
    banned_at: u64,
    listen: Option<SocketAddr>,
) -> NodeHandle {
    let mut storage = MemoryStorage::new();
    storage.write(vec![WriteOp::PutBan {
        ip: LOCALHOST,
        banned_at,
    }]);
    let rules = FixedTargetRules {
        chain_id: ChainId(0x5350),
        target: CompactTarget::EASIEST,
        reward: Amount(1),
    };
    let node = Node::new(default_node_config(), storage, rules, now_secs()).unwrap();
    let mut config = ServiceConfig::new(NETWORK, listen);
    config.tick_interval = TICK_INTERVAL;
    let (handle, _service_task) = start(node, config, NoSessionAuth).await.unwrap();
    handle
}

#[tokio::test]
async fn a_node_started_with_a_stored_ban_does_not_dial_the_banned_address() {
    let handle = start_with_localhost_banned_at(now_secs()).await;
    let banned_peer = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
    handle
        .add_static_peer(banned_peer.local_addr().unwrap())
        .await
        .unwrap();
    // A fixed wait, to show that something does not happen: no connection arrives in the time
    // of many ticks, where the node below, whose ban has ended, dials in one or two.
    let dialed = tokio::time::timeout(TICK_INTERVAL * 25, banned_peer.accept()).await;
    assert!(dialed.is_err(), "the node dialed an address it has banned");
}

#[tokio::test]
async fn a_node_started_with_a_ban_that_has_ended_dials_the_address() {
    let ended_ban = now_secs() - BAN_DURATION_SECS - 1;
    let handle = start_with_localhost_banned_at(ended_ban).await;
    let peer = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
    handle
        .add_static_peer(peer.local_addr().unwrap())
        .await
        .unwrap();
    let dialed = tokio::time::timeout(Duration::from_secs(20), peer.accept()).await;
    assert!(
        dialed.is_ok(),
        "the node did not dial a peer whose ban ended"
    );
}

/// Whether the node has closed `stream` within `within`, without the connection having sent
/// it a byte: the read ends at once with nothing, where an open connection leaves it waiting.
async fn closed_by_the_node(stream: &mut TcpStream, within: Duration) -> bool {
    let mut byte = [0u8; 1];
    matches!(
        tokio::time::timeout(within, stream.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

/// A banned address is refused when its connection is accepted, not after the node has waited
/// for its preamble: the preamble timeout is five seconds, and the connection is closed well
/// within one.
#[tokio::test]
async fn a_connection_from_a_banned_address_is_closed_at_accept() {
    let listen = SocketAddr::from((LOCALHOST, 0));
    let handle = start_listening_with_localhost_banned_at(now_secs(), Some(listen)).await;
    let mut stream = TcpStream::connect(handle.local_addr().unwrap())
        .await
        .unwrap();
    assert!(closed_by_the_node(&mut stream, Duration::from_secs(1)).await);
}

#[tokio::test]
async fn a_connection_from_an_address_whose_ban_ended_is_kept_open_while_it_is_silent() {
    let ended_ban = now_secs() - BAN_DURATION_SECS - 1;
    let listen = SocketAddr::from((LOCALHOST, 0));
    let handle = start_listening_with_localhost_banned_at(ended_ban, Some(listen)).await;
    let mut stream = TcpStream::connect(handle.local_addr().unwrap())
        .await
        .unwrap();
    // A fixed wait, to show that something does not happen: the node waits for the preamble
    // (five seconds), where it closed the banned address's connection at once.
    assert!(!closed_by_the_node(&mut stream, Duration::from_millis(500)).await);
}
