use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;

use rand::SeedableRng;
use rand::rngs::StdRng;
use starknet_pq_discovery::{AddressPolicy, PeerAddress};

use super::{MAX_SERVED_PER_IP_VERSION, ServedAddresses};

fn at(ip: &str) -> PeerAddress {
    PeerAddress::new(SocketAddr::new(ip.parse::<IpAddr>().unwrap(), 9000))
}

#[test]
fn one_address_of_each_group_and_ip_version_is_chosen() {
    let good_nodes = vec![
        at("8.1.0.1"),
        at("8.1.200.2"),
        at("8.2.0.1"),
        at("2a00:1::1"),
        at("2a00:1:5::1"),
        // 6to4 of 8.1.0.1, whose group it shares, in the other IP version.
        at("2002:801:1::1"),
    ];
    let mut random = StdRng::seed_from_u64(1);
    let mut served = ServedAddresses::choose(
        good_nodes,
        AddressPolicy::Internet,
        NonZeroUsize::MIN,
        &mut random,
    );
    served.ipv4.sort();
    assert_eq!(served.ipv4.len(), 2);
    assert_eq!(served.ipv4[0].octets()[..2], [8, 1]);
    assert_eq!(served.ipv4[1], Ipv4Addr::new(8, 2, 0, 1));
    assert_eq!(served.ipv6.len(), 2);
}

#[test]
fn at_most_the_largest_number_is_chosen_and_the_choice_varies() {
    let good_nodes: Vec<PeerAddress> = (0..200)
        .map(|group| at(&format!("8.{group}.0.1")))
        .collect();
    let mut random = StdRng::seed_from_u64(1);
    let mut choose = || {
        ServedAddresses::choose(
            good_nodes.clone(),
            AddressPolicy::Internet,
            NonZeroUsize::MIN,
            &mut random,
        )
    };
    let (first, second) = (choose(), choose());
    assert_eq!(first.ipv4.len(), MAX_SERVED_PER_IP_VERSION);
    assert_eq!(second.ipv4.len(), MAX_SERVED_PER_IP_VERSION);
    assert!(first != second);
}

#[test]
fn a_private_network_serves_every_node() {
    let good_nodes = vec![at("10.0.0.1"), at("10.0.0.2")];
    let mut random = StdRng::seed_from_u64(1);
    let served = ServedAddresses::choose(
        good_nodes,
        AddressPolicy::PrivateNetwork,
        NonZeroUsize::MIN,
        &mut random,
    );
    assert_eq!(served.ipv4.len(), 2);
}

#[test]
fn a_larger_limit_admits_that_many_of_each_group_and_ip_version() {
    let hosts = 1..=5;
    let mut good_nodes: Vec<PeerAddress> = hosts
        .flat_map(|host| [at(&format!("8.1.0.{host}")), at(&format!("2a00:1::{host}"))])
        .collect();
    good_nodes.push(at("8.2.0.1"));
    let mut random = StdRng::seed_from_u64(1);
    let served = ServedAddresses::choose(
        good_nodes,
        AddressPolicy::Internet,
        NonZeroUsize::new(3).unwrap(),
        &mut random,
    );
    let num_in_group = |group| {
        let is_in_group = |ip: &&Ipv4Addr| ip.octets()[..2] == [8, group];
        served.ipv4.iter().filter(is_in_group).count()
    };
    assert_eq!([num_in_group(1), num_in_group(2)], [3, 1]);
    assert_eq!(served.ipv6.len(), 3);
}
