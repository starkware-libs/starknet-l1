use std::collections::BTreeSet;
use std::net::SocketAddr;

use starknet_pq_discovery::{AddressPolicy, PeerAddress};
use starknet_pq_p2p::units::ProtocolVersion;
use starknet_pq_pow::work::Work;

use super::{
    FORGET_AFTER_SECS, MAX_NODES, MAX_PROVEN_PER_GROUP, MAX_UNPROVEN_PER_SOURCE_GROUP, NodeClaims,
    NodeTable, ProvenNode, REVISIT_SECS, ServingRules,
};
use crate::reliability::Reliability;

const NOW: u64 = 1_800_000_000;
const PORT: u16 = 9000;
const RULES: ServingRules = ServingRules {
    port: PORT,
    min_version: ProtocolVersion::V1,
    min_work: Work::ZERO,
};

/// An address the internet routes, in the network group `[8, group]`.
fn address(group: u8, host: u16) -> PeerAddress {
    let [high, low] = host.to_be_bytes();
    PeerAddress::new(SocketAddr::from(([8, group, high, low], PORT)))
}

fn claims(work: u128) -> NodeClaims {
    NodeClaims {
        version: ProtocolVersion::V1,
        work: Work::from(work),
    }
}

/// A table that heard of `addresses` from a node of another group.
fn table_of(addresses: &[PeerAddress]) -> NodeTable {
    let mut table = NodeTable::new(AddressPolicy::Internet);
    for heard in addresses {
        assert!(table.add_heard(*heard, address(255, 1)));
    }
    table
}

/// A table of `MAX_NODES` nodes that never answered, in the groups `[8, 0]` to `[8, 49]`.
fn full_table() -> NodeTable {
    let mut table = NodeTable::new(AddressPolicy::Internet);
    let num_hosts = u16::try_from(MAX_UNPROVEN_PER_SOURCE_GROUP).unwrap();
    let num_groups = u8::try_from(MAX_NODES / MAX_UNPROVEN_PER_SOURCE_GROUP).unwrap();
    for group in 0..num_groups {
        for host in 0..num_hosts {
            assert!(table.add_heard(address(group, host), address(100 + group, 1)));
        }
    }
    assert_eq!(table.num_nodes(), MAX_NODES);
    table
}

#[test]
fn a_node_is_served_after_it_answers_and_not_after_it_fails() {
    let node = address(1, 1);
    let mut table = table_of(&[node]);
    assert_eq!(table.served_nodes(&RULES), []);
    table.record_success(node, claims(0), NOW);
    assert_eq!(table.served_nodes(&RULES), [node]);
    table.record_failure(node, NOW + REVISIT_SECS);
    assert_eq!(table.served_nodes(&RULES), []);
    table.record_success(node, claims(0), NOW + 3 * REVISIT_SECS);
    assert_eq!(table.served_nodes(&RULES), [node]);
}

#[test]
fn a_node_on_another_port_or_with_too_little_to_claim_is_not_served() {
    let other_port = PeerAddress::new(SocketAddr::from(([8, 2, 0, 1], PORT + 1)));
    let (little_work, enough_work, old) = (address(3, 1), address(4, 1), address(5, 1));
    let mut table = table_of(&[other_port, little_work, enough_work, old]);
    table.record_success(other_port, claims(100), NOW);
    table.record_success(little_work, claims(99), NOW);
    table.record_success(enough_work, claims(100), NOW);
    let old_claims = NodeClaims {
        version: ProtocolVersion(0),
        ..claims(100)
    };
    table.record_success(old, old_claims, NOW);
    let rules = ServingRules {
        min_work: Work::from(100),
        ..RULES
    };
    assert_eq!(table.served_nodes(&rules), [enough_work]);
}

#[test]
fn a_seed_the_policy_refuses_is_visited_and_never_served() {
    let seed = PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], PORT)));
    let mut table = NodeTable::new(AddressPolicy::Internet);
    assert!(!table.add_heard(seed, address(1, 1)));
    table.set_seeds(BTreeSet::from([seed]));
    assert_eq!(table.take_due(10, NOW), [seed]);
    table.record_success(seed, claims(0), NOW);
    assert_eq!(table.served_nodes(&RULES), []);
}

#[test]
fn an_address_that_never_answers_is_forgotten_and_a_seed_is_not() {
    let (heard, seed) = (address(1, 1), address(2, 1));
    let mut table = table_of(&[heard]);
    table.set_seeds(BTreeSet::from([seed]));
    for num_nodes_left in [2, 2, 1] {
        table.record_failure(heard, NOW);
        table.record_failure(seed, NOW);
        assert_eq!(table.num_nodes(), num_nodes_left);
    }
    // The seed's wait has not grown.
    assert_eq!(table.take_due(10, NOW + REVISIT_SECS), [seed]);
}

#[test]
fn a_node_that_answered_once_is_forgotten_after_a_month_without() {
    let node = address(1, 1);
    let mut table = table_of(&[node]);
    table.record_success(node, claims(0), NOW);
    table.record_failure(node, NOW + FORGET_AFTER_SECS);
    assert_eq!(table.num_nodes(), 1);
    table.record_failure(node, NOW + FORGET_AFTER_SECS + 1);
    assert_eq!(table.num_nodes(), 0);
}

#[test]
fn each_failure_in_a_row_doubles_the_wait() {
    let node = address(1, 1);
    let mut table = table_of(&[node]);
    table.record_success(node, claims(0), NOW);
    let mut now = NOW;
    for wait in [2, 4, 8, 16, 32, 64, 64].map(|factor| factor * REVISIT_SECS) {
        table.record_failure(node, now);
        assert_eq!(table.take_due(1, now + wait - 1), []);
        assert_eq!(table.take_due(1, now + wait), [node]);
        now += wait;
    }
}

#[test]
fn a_node_taken_to_visit_is_not_due_again_at_once() {
    let node = address(1, 1);
    let mut table = table_of(&[node]);
    assert_eq!(table.take_due(10, NOW), [node]);
    assert_eq!(table.take_due(10, NOW + REVISIT_SECS - 1), []);
    assert_eq!(table.take_due(10, NOW + REVISIT_SECS), [node]);
}

#[test]
fn proven_and_unproven_nodes_take_turns() {
    let proven = [address(1, 1), address(1, 2)];
    let unproven = [address(2, 1), address(2, 2), address(2, 3), address(2, 4)];
    let mut table = table_of(&proven);
    for node in proven {
        table.record_success(node, claims(0), NOW - REVISIT_SECS);
    }
    for node in unproven {
        assert!(table.add_heard(node, address(3, 1)));
    }
    assert_eq!(table.take_due(3, NOW), [proven[0], unproven[0], proven[1]]);
    assert_eq!(table.take_due(10, NOW), unproven[1..]);
}

#[test]
fn the_turns_hold_when_nodes_are_taken_one_at_a_time() {
    let proven_nodes = [address(1, 1), address(1, 2), address(1, 3)];
    let unproven_nodes = [address(2, 1), address(2, 2)];
    let mut table = table_of(&proven_nodes);
    for node in proven_nodes {
        table.record_success(node, claims(0), NOW - REVISIT_SECS);
    }
    for node in unproven_nodes {
        assert!(table.add_heard(node, address(3, 1)));
    }
    let taken_nodes: Vec<_> = (0..5).flat_map(|_| table.take_due(1, NOW)).collect();
    let [first_proven, second_proven, third_proven] = proven_nodes;
    let [first_unproven, second_unproven] = unproven_nodes;
    assert_eq!(
        taken_nodes,
        [
            first_proven,
            first_unproven,
            second_proven,
            second_unproven,
            third_proven
        ]
    );
}

#[test]
fn one_group_tells_a_bounded_number_of_addresses() {
    let mut table = NodeTable::new(AddressPolicy::Internet);
    let max_hosts = u16::try_from(MAX_UNPROVEN_PER_SOURCE_GROUP).unwrap();
    for host in 0..max_hosts {
        assert!(table.add_heard(address(1, host), address(9, 1)));
    }
    // Another address of the same group is no new source, another group is.
    assert!(!table.add_heard(address(1, max_hosts), address(9, 2)));
    assert!(table.add_heard(address(1, max_hosts), address(10, 1)));
    // An address that answers, or is forgotten, makes room.
    table.record_success(address(1, 0), claims(0), NOW);
    assert!(table.add_heard(address(1, max_hosts + 1), address(9, 2)));
    assert!(!table.add_heard(address(1, max_hosts + 2), address(9, 2)));
    for _ in 0..3 {
        table.record_failure(address(1, 1), NOW);
    }
    assert!(table.add_heard(address(1, max_hosts + 2), address(9, 2)));
}

#[test]
fn one_group_runs_a_bounded_number_of_nodes() {
    let mut table = NodeTable::new(AddressPolicy::Internet);
    let max_hosts = u16::try_from(MAX_PROVEN_PER_GROUP).unwrap();
    for host in 0..=max_hosts {
        assert!(table.add_heard(address(1, host), address(9, 1)));
        table.record_success(address(1, host), claims(0), NOW);
    }
    assert_eq!(table.num_nodes(), MAX_PROVEN_PER_GROUP);
    // One that is forgotten makes room.
    table.record_failure(address(1, 0), NOW + FORGET_AFTER_SECS + 1);
    assert!(table.add_heard(address(1, max_hosts), address(9, 1)));
    table.record_success(address(1, max_hosts), claims(0), NOW);
    assert_eq!(table.num_nodes(), MAX_PROVEN_PER_GROUP);
}

#[test]
fn a_restored_node_is_served_once_it_answers_again() {
    let node = address(1, 1);
    let mut reliability = Reliability::default();
    reliability.record_visit(true, 0);
    let mut table = NodeTable::new(AddressPolicy::Internet);
    assert!(table.restore(node, ProvenNode::restored(reliability, NOW, NOW)));
    assert_eq!(table.served_nodes(&RULES), []);
    assert_eq!(table.take_due(1, NOW), [node]);
    table.record_success(node, claims(0), NOW + 1);
    assert_eq!(table.served_nodes(&RULES), [node]);
}

#[test]
fn an_earlier_seed_is_kept_only_if_it_answered_and_its_address_is_accepted() {
    let (silent, answered, lasting) = (address(1, 1), address(2, 1), address(3, 1));
    let private = PeerAddress::new(SocketAddr::from(([10, 0, 0, 1], PORT)));
    let mut table = NodeTable::new(AddressPolicy::Internet);
    table.set_seeds(BTreeSet::from([silent, answered, lasting, private]));
    table.record_success(answered, claims(0), NOW);
    table.record_success(private, claims(0), NOW);
    table.set_seeds(BTreeSet::from([lasting]));
    assert_eq!(table.num_nodes(), 2);
    assert_eq!(table.served_nodes(&RULES), [answered]);
    // It is forgotten as any other node is.
    table.record_failure(answered, NOW + FORGET_AFTER_SECS + 1);
    assert_eq!(table.num_nodes(), 1);
}

#[test]
fn a_seed_over_the_bound_of_its_group_leaves_when_it_is_no_seed() {
    let mut table = NodeTable::new(AddressPolicy::Internet);
    let max_hosts = u16::try_from(MAX_PROVEN_PER_GROUP).unwrap();
    for host in 0..max_hosts {
        assert!(table.add_heard(address(1, host), address(9, 1)));
        table.record_success(address(1, host), claims(0), NOW);
    }
    let seed = address(1, max_hosts);
    table.set_seeds(BTreeSet::from([seed]));
    table.record_success(seed, claims(0), NOW);
    assert_eq!(table.num_nodes(), MAX_PROVEN_PER_GROUP + 1);
    table.set_seeds(BTreeSet::new());
    assert_eq!(table.num_nodes(), MAX_PROVEN_PER_GROUP);
    // The group is as full as before the seed came.
    assert!(table.add_heard(seed, address(9, 1)));
    table.record_success(seed, claims(0), NOW);
    assert_eq!(table.num_nodes(), MAX_PROVEN_PER_GROUP);
}

#[test]
fn a_full_table_takes_no_other_node() {
    let mut table = full_table();
    let other = address(200, 1);
    let stored = ProvenNode::restored(Reliability::default(), NOW, NOW);
    assert!(!table.add_heard(other, address(201, 1)));
    assert!(!table.restore(other, stored.clone()));
    assert_eq!(table.num_nodes(), MAX_NODES);
    // One that is forgotten makes room.
    for _ in 0..3 {
        table.record_failure(address(0, 0), NOW);
    }
    assert!(table.restore(other, stored));
    assert!(!table.add_heard(address(200, 2), address(201, 1)));
}

#[test]
fn an_earlier_seed_that_answered_takes_the_room_of_one_that_did_not() {
    // The one that answered comes first in the order of addresses.
    let (answered, silent, new_seed) = (address(0, 0), address(0, 1), address(200, 1));
    let mut table = full_table();
    table.set_seeds(BTreeSet::from([answered, silent]));
    table.record_success(answered, claims(0), NOW);
    table.set_seeds(BTreeSet::from([new_seed]));
    assert_eq!(table.num_nodes(), MAX_NODES);
    assert_eq!(table.served_nodes(&RULES), [answered]);
    // Without room, one that answered goes too.
    table.set_seeds(BTreeSet::from([answered, new_seed]));
    table.set_seeds(BTreeSet::from([new_seed, address(200, 2)]));
    assert_eq!(table.num_nodes(), MAX_NODES);
    assert_eq!(table.served_nodes(&RULES), []);
}

#[test]
fn an_earlier_seed_takes_the_room_of_one_over_the_bound_of_its_group() {
    let max_hosts = u16::try_from(MAX_PROVEN_PER_GROUP).unwrap();
    // The one within the bounds comes first in the order of addresses.
    let (within, over, new_seed) = (address(0, 0), address(1, max_hosts), address(200, 1));
    let mut table = full_table();
    for host in 0..max_hosts {
        table.record_success(address(1, host), claims(0), NOW);
    }
    table.set_seeds(BTreeSet::from([within, over]));
    table.record_success(within, claims(0), NOW);
    table.record_success(over, claims(0), NOW);
    table.set_seeds(BTreeSet::from([new_seed]));
    assert_eq!(table.num_nodes(), MAX_NODES);
    let served_nodes = table.served_nodes(&RULES);
    assert_eq!(served_nodes.len(), MAX_PROVEN_PER_GROUP + 1);
    assert!(served_nodes.contains(&within));
    assert!(!served_nodes.contains(&over));
}
