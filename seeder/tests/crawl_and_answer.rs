//! A seeder beside two real nodes on localhost: it is given one, hears of the other from it, and
//! answers a DNS query with the other's address.

#![expect(
    clippy::unwrap_used,
    reason = "a helper of a flow test fails the test by panicking"
)]

// The nodes and the peer driven by hand of `starknet-pq-net`'s own flows.
#[path = "../../crates/starknet-pq-net/tests/common/test_config.rs"]
mod test_config;
#[path = "../../crates/starknet-pq-net/tests/common/test_peer.rs"]
#[expect(
    dead_code,
    reason = "this flow uses some of the helpers of a hand-driven peer"
)]
mod test_peer;

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use domain::base::iana::Rtype;
use domain::base::{Message as DnsMessage, MessageBuilder};
use domain::rdata::A;
use starknet_pq_discovery::{AddressPolicy, PeerAddress, SeenAddress};
use starknet_pq_net::framing::write_message;
use starknet_pq_net::service::ServiceConfig;
use starknet_pq_net::unix_clock::now_secs;
use starknet_pq_p2p::message::Message;
use starknet_pq_p2p::units::ProtocolVersion;
use starknet_pq_pow::work::Work;
use starknet_pq_seeder::crawler::CrawlerConfig;
use starknet_pq_seeder::node_table::ServingRules;
use starknet_pq_seeder::probe::VisitTimeouts;
use starknet_pq_seeder::seed_zone::{DomainName, SeedZone};
use starknet_pq_seeder::seeder::{DnsConfig, RunningSeeder, SeederConfig};
use tokio::net::UdpSocket;

use crate::test_config::NETWORK;
use crate::test_peer::{NOT_WITHIN_A_TEST, WAIT, dialing_peer, spawn_node};

const SEED_NAME: &str = "seed.example.com";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeder_answers_with_a_node_it_heard_of_from_its_seed() {
    let private_network = |config: &mut ServiceConfig| {
        config.address_policy = AddressPolicy::PrivateNetwork;
    };
    let seed_node = spawn_node(private_network).await;
    let other_node = spawn_node(private_network).await;
    let other_address = other_node.local_addr().unwrap();

    // The seed node hears of the other, as it will from the network's gossip.
    let (_from_seed_node, mut to_seed_node) = dialing_peer(&seed_node).await;
    let news = SeenAddress {
        address: PeerAddress::new(other_address),
        last_seen: now_secs(),
    };
    write_message(&mut to_seed_node, &Message::Addr(vec![news]))
        .await
        .unwrap();

    let directory = tempfile::tempdir().unwrap();
    let state_path = directory.path().join("nodes.json");
    let seeder = RunningSeeder::start(SeederConfig {
        seeds: vec![seed_node.local_addr().unwrap().to_string()],
        policy: AddressPolicy::PrivateNetwork,
        crawler: CrawlerConfig {
            chain_id: NETWORK,
            serving_rules: ServingRules {
                // Of the two nodes, the other alone listens on this port: an answer is about it.
                port: other_address.port(),
                min_version: ProtocolVersion::V1,
                min_work: Work::from(1),
            },
            visit_timeouts: VisitTimeouts {
                dial: WAIT,
                handshake: WAIT,
                answer: WAIT,
            },
            max_visits: 4,
            tick_interval: Duration::from_millis(20),
            // The first good node is served without waiting for the next choice.
            choice_interval: NOT_WITHIN_A_TEST,
            max_per_group: NonZeroUsize::MIN,
            state_path: Some(state_path.clone()),
            save_interval: WAIT,
        },
        dns: Some(DnsConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            zone: SeedZone {
                seed_name: SEED_NAME.parse().unwrap(),
                server_name: "ns.example.com".parse().unwrap(),
                contact: "hostmaster.example.com".parse().unwrap(),
            },
        }),
    })
    .await
    .unwrap();

    let deadline = Instant::now() + WAIT;
    loop {
        let answer = look_up(seeder.dns_addr.unwrap()).await;
        if answer == [Ipv4Addr::LOCALHOST] {
            break;
        }
        assert!(answer.is_empty(), "an address of no node: {answer:?}");
        assert!(Instant::now() < deadline, "the other node was never served");
        // Under the server's limit of queries a second.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // Both nodes are stored when it stops.
    seeder.stop().await;
    let state = std::fs::read_to_string(state_path).unwrap();
    for address in [seed_node.local_addr().unwrap(), other_address] {
        assert!(state.contains(&format!("\"{address}\"")), "{state}");
    }
}

/// The IPv4 addresses the server at `server` answers with.
async fn look_up(server: SocketAddr) -> Vec<Ipv4Addr> {
    let mut question = MessageBuilder::new_vec().question();
    question
        .push((SEED_NAME.parse::<DomainName>().unwrap(), Rtype::A))
        .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(server).await.unwrap();
    client.send(&question.finish()).await.unwrap();
    let mut buffer = [0; 512];
    let num_bytes = tokio::time::timeout(WAIT, client.recv(&mut buffer))
        .await
        .expect("no answer from the DNS server in time")
        .unwrap();
    let message = DnsMessage::from_slice(&buffer[..num_bytes]).unwrap();
    let records = message.answer().unwrap().limit_to::<A>();
    records
        .map(|record| record.unwrap().data().addr())
        .collect()
}
