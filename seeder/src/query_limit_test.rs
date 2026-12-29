use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;

use super::{COUNTING_PERIOD, MAX_CLIENTS, MAX_QUERIES_PER_CLIENT, QueryLimit};

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

#[test]
fn a_client_is_answered_up_to_the_limit_in_each_period() {
    let start = Instant::now();
    let mut limit = QueryLimit::new(start);
    for _ in 0..MAX_QUERIES_PER_CLIENT {
        assert!(limit.allow(ip("8.1.0.1"), start));
    }
    assert!(!limit.allow(ip("8.1.0.1"), start));
    // The same client, as a socket of both IP versions names it.
    assert!(!limit.allow(ip("::ffff:8.1.0.1"), start));
    assert!(limit.allow(ip("8.1.0.2"), start));
    assert!(limit.allow(ip("8.1.0.1"), start + COUNTING_PERIOD));
}

#[test]
fn the_addresses_of_one_ipv6_network_are_one_client() {
    let start = Instant::now();
    let mut limit = QueryLimit::new(start);
    for host in 0..MAX_QUERIES_PER_CLIENT {
        assert!(limit.allow(ip(&format!("2a00:1:2:3::{host:x}")), start));
    }
    assert!(!limit.allow(ip("2a00:1:2:3:ffff::"), start));
    assert!(limit.allow(ip("2a00:1:2:4::"), start));
}

#[test]
fn past_the_most_clients_a_new_one_is_not_answered() {
    let start = Instant::now();
    let mut limit = QueryLimit::new(start);
    let max_clients = u32::try_from(MAX_CLIENTS).unwrap();
    for client in 0..max_clients {
        assert!(limit.allow(Ipv4Addr::from_bits(client).into(), start));
    }
    assert!(!limit.allow(Ipv4Addr::from_bits(max_clients).into(), start));
    assert!(limit.allow(Ipv4Addr::from_bits(0).into(), start));
}
