use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::time::Duration;

use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_p2p::units::{ChainId, ProtocolVersion};
use starknet_pq_pow::work::Work;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use super::{Crawler, CrawlerConfig, MAX_HEARD_AGE_SECS, is_recent};
use crate::node_table::{NodeClaims, NodeTable, ServingRules};
use crate::probe::{NodeReport, VisitError, VisitTimeouts};
use crate::served_addresses::ServedAddresses;

#[test]
fn an_address_last_seen_over_a_month_ago_or_in_the_future_is_passed_over() {
    const NOW: u64 = 1_800_000_000;
    let is_visited = |last_seen| {
        let address = PeerAddress::new(SocketAddr::from(([8, 1, 0, 1], 9000)));
        is_recent(&SeenAddress { address, last_seen }, NOW)
    };
    assert!(is_visited(NOW));
    assert!(is_visited(NOW - MAX_HEARD_AGE_SECS));
    assert!(!is_visited(NOW - MAX_HEARD_AGE_SECS - 1));
    assert!(!is_visited(NOW + 60 * 60));
}

#[test]
fn the_last_choice_stays_when_no_node_is_good_any_more() {
    const WAIT: Duration = Duration::from_secs(20);
    let config = CrawlerConfig {
        chain_id: ChainId::TESTNET,
        serving_rules: ServingRules {
            port: 9000,
            min_version: ProtocolVersion::V1,
            min_work: Work::ZERO,
        },
        visit_timeouts: VisitTimeouts {
            dial: WAIT,
            handshake: WAIT,
            answer: WAIT,
        },
        max_visits: 1,
        tick_interval: WAIT,
        choice_interval: WAIT,
        max_per_group: NonZeroUsize::MIN,
        state_path: None,
        save_interval: WAIT,
    };
    let node_ip = Ipv4Addr::new(8, 1, 0, 1);
    let node = PeerAddress::new(SocketAddr::from((node_ip, 9000)));
    let mut table = NodeTable::new(AddressPolicy::Internet);
    assert!(table.add_heard(
        node,
        PeerAddress::new(SocketAddr::from(([8, 2, 0, 1], 9000)))
    ));
    let (served_sender, served) = watch::channel(ServedAddresses::default());
    let mut crawler = Crawler::new(config, table, served_sender);
    let report = NodeReport {
        claims: NodeClaims {
            version: ProtocolVersion::V1,
            work: Work::ZERO,
        },
        addresses: Vec::new(),
    };
    crawler.record_visit(node, Ok(report));
    assert_eq!(served.borrow().ipv4, [node_ip]);
    crawler.record_visit(node, Err(VisitError::HandshakeTimedOut));
    assert_eq!(crawler.good_nodes(), []);
    crawler.publish_choice();
    assert_eq!(served.borrow().ipv4, [node_ip]);
}

#[tokio::test]
async fn a_finished_visit_makes_room_for_the_next_without_a_tick() {
    const WAIT: Duration = Duration::from_secs(20);
    // Longer than the test waits: only the first tick, at the start, comes within it.
    const NO_SECOND_TICK: Duration = Duration::from_secs(3_600);
    let config = CrawlerConfig {
        chain_id: ChainId::TESTNET,
        serving_rules: ServingRules {
            port: 9000,
            min_version: ProtocolVersion::V1,
            min_work: Work::ZERO,
        },
        visit_timeouts: VisitTimeouts {
            dial: WAIT,
            handshake: WAIT,
            answer: WAIT,
        },
        max_visits: 1,
        tick_interval: NO_SECOND_TICK,
        choice_interval: NO_SECOND_TICK,
        max_per_group: NonZeroUsize::MIN,
        state_path: None,
        save_interval: NO_SECOND_TICK,
    };
    // Two peers that hang up on whoever connects, so that a visit to either fails at once.
    let mut table = NodeTable::new(AddressPolicy::PrivateNetwork);
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for listener in [&first, &second] {
        let address = PeerAddress::new(listener.local_addr().unwrap());
        assert!(table.add_heard(address, address));
    }
    let (served_sender, _served) = watch::channel(ServedAddresses::default());
    let (_seed_sender, seed_receiver) = mpsc::channel(1);
    let crawler = tokio::spawn(Crawler::new(config, table, served_sender).run(seed_receiver));
    // Whichever is visited first: each hangs up as soon as it has accepted.
    let hang_up = |listener: TcpListener| async move { listener.accept().await.map(drop) };
    let visits = async { tokio::join!(hang_up(first), hang_up(second)) };
    let (first_visit, second_visit) = timeout(WAIT, visits).await.expect("a visit to each peer");
    first_visit.unwrap();
    second_visit.unwrap();
    crawler.abort();
}
