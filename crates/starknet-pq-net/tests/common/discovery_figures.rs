//! The figures a node reports of its peer discovery, waited for.

use std::time::{Duration, Instant};

use starknet_pq_net::discovery_stats::DiscoveryCounts;
use starknet_pq_net::service::NodeHandle;

use crate::test_peer::WAIT;

/// Waits until `node`'s figures of discovery satisfy `is_reached`, which `awaited` describes, and
/// returns them as they are once the service has handled what made them so. The service writes
/// the figures of one event one after another, so the first that satisfy `is_reached` may
/// lack the others.
pub(super) async fn counts_once(
    node: &NodeHandle,
    awaited: &str,
    is_reached: impl Fn(&DiscoveryCounts) -> bool,
) -> DiscoveryCounts {
    let deadline = Instant::now() + WAIT;
    loop {
        let counts = node.discovery_counts();
        if is_reached(&counts) {
            // The service answers between events, so the one it was handling is over.
            node.num_peers().await.unwrap();
            return node.discovery_counts();
        }
        assert!(
            Instant::now() < deadline,
            "{awaited}: not in time: {counts:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
