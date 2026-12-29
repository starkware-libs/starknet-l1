use std::collections::BTreeSet;
use std::future::pending;
use std::net::SocketAddr;
use std::time::Duration;

use starknet_pq_discovery::PeerAddress;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::{RunningSeeder, look_up_seeds};

const WAIT: Duration = Duration::from_secs(20);

#[tokio::test]
async fn a_seeder_whose_dns_server_ended_has_failed() {
    let mut seeder = RunningSeeder {
        dns_addr: None,
        seed_lookup: tokio::spawn(pending()),
        crawler: tokio::spawn(pending()),
        dns_server: Some(tokio::spawn(async {})),
    };
    timeout(WAIT, seeder.failed()).await.unwrap();
}

#[tokio::test]
async fn a_seeder_whose_crawler_ended_has_failed() {
    let mut seeder = RunningSeeder {
        dns_addr: None,
        seed_lookup: tokio::spawn(pending()),
        crawler: tokio::spawn(async {}),
        dns_server: None,
    };
    timeout(WAIT, seeder.failed()).await.unwrap();
}

#[tokio::test]
async fn a_round_of_lookups_sends_the_addresses_of_every_seed_found_at_once() {
    let seeds = ["127.0.0.1:1", "not an address:1", "127.0.0.1:2"].map(str::to_owned);
    let (seed_sender, mut seed_receiver) = mpsc::channel(1);
    let lookup = tokio::spawn(look_up_seeds(seeds.to_vec(), seed_sender));
    let sent = timeout(WAIT, seed_receiver.recv()).await.unwrap();
    let addresses = [1, 2].map(|port| PeerAddress::new(SocketAddr::from(([127, 0, 0, 1], port))));
    assert_eq!(sent, Some(BTreeSet::from(addresses)));
    lookup.abort();
}
