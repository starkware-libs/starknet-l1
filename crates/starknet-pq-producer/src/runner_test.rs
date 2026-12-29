use std::collections::BTreeSet;
use std::future::ready;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::AddressPolicy;
use starknet_pq_net::service::{NodeEvent, ServiceConfig};
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::units::{ChainId, Height, PeerId};
use tokio::sync::broadcast;

use super::{DiscoveryOverrides, PeerChanges, Status, log_events, refresh_peers};

#[test]
fn the_status_line_shows_every_figure_and_where_the_proven_chain_ends() {
    let status = Status {
        height: Height(30),
        head: BlockHash::from([0xab; 32]),
        num_peers: 3,
        pool_size: 4,
        own_in_chain: 10,
        num_reorgs: 2,
        max_reorg_depth: 5,
        blocks_with_txs: 21,
        txs_pooled: 59,
        proven_height: Height(24),
    };
    assert_eq!(
        status.to_string(),
        "h=30 head=abababababab peers=3 pool=4 in-chain=10 reorgs=2 (max depth 5) \
         blocks-with-txs=21 txs-pooled=59 proven=24"
    );
}

#[test]
fn a_changed_name_keeps_addresses_still_configured_elsewhere() {
    let fixed_peer = SocketAddr::from(([127, 0, 0, 1], 1000));
    let shared_peer = SocketAddr::from(([127, 0, 0, 1], 1001));
    let replacement = SocketAddr::from(([127, 0, 0, 1], 1002));
    let mut resolved = [BTreeSet::new(), BTreeSet::new()];
    let mut refresh = |answers| refresh_peers(&[fixed_peer], &mut resolved, answers);

    assert_eq!(
        refresh(vec![
            Some(BTreeSet::from([fixed_peer, shared_peer])),
            Some(BTreeSet::from([shared_peer])),
        ]),
        PeerChanges {
            added: vec![shared_peer],
            removed: vec![]
        }
    );
    // The first name moves. A failed second lookup must keep its last address.
    assert_eq!(
        refresh(vec![Some(BTreeSet::from([replacement])), None]),
        PeerChanges {
            added: vec![replacement],
            removed: vec![]
        }
    );
    assert_eq!(
        refresh(vec![None, Some(BTreeSet::from([replacement]))]),
        PeerChanges {
            added: vec![],
            removed: vec![shared_peer]
        }
    );
}

#[tokio::test]
async fn subscription_and_lag_each_refresh_the_head_without_another_block() {
    let (sender, events) = broadcast::channel(1);
    // Only a peer event survives the gap.
    for peer in [PeerId(1), PeerId(2)] {
        sender
            .send(NodeEvent::PeerDisconnected {
                peer,
                addr: SocketAddr::from(([127, 0, 0, 1], 1000)),
            })
            .unwrap();
    }
    drop(sender);

    let mut num_refreshes = 0;
    log_events(
        events,
        || {
            num_refreshes += 1;
            ready(Ok(()))
        },
        || ready(Ok(0)),
    )
    .await
    .unwrap();
    assert_eq!(num_refreshes, 2);
}

#[test]
fn default_overrides_of_discovery_leave_the_service_s_configuration_as_it_is() {
    let chain_id = ChainId::from_static("DEV_7");
    let mut service_config = ServiceConfig::new(chain_id, None);
    DiscoveryOverrides::default().apply_to(&mut service_config);
    assert_eq!(service_config, ServiceConfig::new(chain_id, None));
}

#[test]
fn overrides_of_discovery_set_the_policy_and_each_interval_that_is_given() {
    let chain_id = ChainId::from_static("DEV_7");
    let mut service_config = ServiceConfig::new(chain_id, None);
    DiscoveryOverrides {
        address_policy: AddressPolicy::PrivateNetwork,
        address_forward_interval: Some(Duration::from_secs(1)),
        self_announcement_interval: Some(Duration::from_secs(60)),
        feeler_interval: Some(Duration::from_secs(5)),
    }
    .apply_to(&mut service_config);

    let mut expected = ServiceConfig::new(chain_id, None);
    expected.address_policy = AddressPolicy::PrivateNetwork;
    expected.address_forward_interval = Duration::from_secs(1);
    expected.self_announcement_interval = Duration::from_secs(60);
    expected.feeler_interval = Duration::from_secs(5);
    assert_eq!(service_config, expected);
}
