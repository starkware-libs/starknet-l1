//! Discovery over localhost (design §1.1, §1.5): a node dials a node it heard of from a peer.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

#[path = "common/test_config.rs"]
mod test_config;
#[path = "common/test_peer.rs"]
#[expect(
    dead_code,
    reason = "this flow drives nodes alone, with none of the helpers of a hand-driven peer"
)]
mod test_peer;

use std::time::{Duration, Instant};

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_net::service::NodeHandle;

use crate::test_peer::{NOT_WITHIN_A_TEST, WAIT, spawn_node};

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

/// A node of a private network with `max_outbound` outbound slots, which forwards and
/// announces addresses at once and sends no ping within a test.
async fn spawn_private_node(max_outbound: usize) -> NodeHandle {
    spawn_node(|config| {
        config.ping_interval = NOT_WITHIN_A_TEST;
        config.address_policy = AddressPolicy::PrivateNetwork;
        config.address_forward_interval = Duration::from_millis(20);
        config.peer_manager.max_outbound = max_outbound;
    })
    .await
}
