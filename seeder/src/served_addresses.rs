//! The addresses the DNS server answers with: a random choice of the good nodes, a bounded
//! number per network group, so that one party that runs many nodes in one range of addresses is
//! a small part of the answers. `dnsseedrs` chooses one per group, which is the default here.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroUsize;

use rand::Rng;
use rand::seq::SliceRandom;
use starknet_pq_discovery::{AddressPolicy, PeerAddress};

use crate::node_table::count_up;

/// The most addresses of each IP version to answer from until the next choice.
pub const MAX_SERVED_PER_IP_VERSION: usize = 100;

/// The addresses queries are answered from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServedAddresses {
    pub ipv4: Vec<Ipv4Addr>,
    pub ipv6: Vec<Ipv6Addr>,
}

impl ServedAddresses {
    /// Chooses among `good_nodes`, all of the network's default port, at most `max_per_group` of
    /// each network group and IP version.
    pub fn choose(
        mut good_nodes: Vec<PeerAddress>,
        policy: AddressPolicy,
        max_per_group: NonZeroUsize,
        random: &mut impl Rng,
    ) -> Self {
        good_nodes.shuffle(random);
        let mut ipv4 = Vec::new();
        let mut ipv6 = Vec::new();
        // Per IP version: a node reached over both is worth having in both kinds of answer.
        let mut num_ipv4_by_group = HashMap::new();
        let mut num_ipv6_by_group = HashMap::new();
        for address in good_nodes {
            let group = policy.group(address);
            match address.socket_addr().ip() {
                IpAddr::V4(ip) => {
                    if ipv4.len() < MAX_SERVED_PER_IP_VERSION
                        && count_up(&mut num_ipv4_by_group, group, max_per_group.get())
                    {
                        ipv4.push(ip);
                    }
                }
                IpAddr::V6(ip) => {
                    if ipv6.len() < MAX_SERVED_PER_IP_VERSION
                        && count_up(&mut num_ipv6_by_group, group, max_per_group.get())
                    {
                        ipv6.push(ip);
                    }
                }
            }
        }
        Self { ipv4, ipv6 }
    }

    pub fn is_empty(&self) -> bool {
        let Self { ipv4, ipv6 } = self;
        ipv4.is_empty() && ipv6.is_empty()
    }
}

#[cfg(test)]
#[path = "served_addresses_test.rs"]
mod served_addresses_test;
