use std::fs::{self, File};
use std::net::SocketAddr;

use starknet_pq_discovery::{AddressPolicy, PeerAddress};
use starknet_pq_p2p::units::{ChainId, ProtocolVersion};
use starknet_pq_pow::work::Work;

use super::{
    MAX_STATE_FILE_BYTES, MAX_STORED_NODE_BYTES, StateFileError, StoredNode, read_state,
    write_state,
};
use crate::node_table::{NodeClaims, NodeTable, ProvenNode};

const NOW: u64 = 1_800_000_000;

/// A table with one node that answered and one that has not yet.
fn table_with_two_nodes() -> (NodeTable, PeerAddress) {
    let [answered, silent] =
        [1, 2].map(|host| PeerAddress::new(SocketAddr::from(([8, 1, 0, host], 9000))));
    let mut table = NodeTable::new(AddressPolicy::Internet);
    assert!(table.add_heard(answered, silent));
    assert!(table.add_heard(silent, answered));
    let claims = NodeClaims {
        version: ProtocolVersion::V1,
        work: Work::from(7),
    };
    table.record_success(answered, claims, NOW);
    (table, answered)
}

#[test]
fn the_nodes_that_answered_are_read_back() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nodes.json");
    let (table, answered) = table_with_two_nodes();
    // Twice: the second replaces the first.
    write_state(&path, ChainId::TESTNET, &table).unwrap();
    write_state(&path, ChainId::TESTNET, &table).unwrap();

    let mut read_table = NodeTable::new(AddressPolicy::Internet);
    read_state(&path, ChainId::TESTNET, &mut read_table).unwrap();
    let read_nodes: Vec<(PeerAddress, &ProvenNode)> = read_table.proven_nodes().collect();
    let (_, stored) = table.proven_nodes().next().unwrap();
    assert_eq!(
        read_nodes,
        [(
            answered,
            &ProvenNode::restored(stored.reliability.clone(), NOW, NOW)
        )]
    );
}

#[test]
fn a_missing_file_holds_no_nodes() {
    let directory = tempfile::tempdir().unwrap();
    let mut table = NodeTable::new(AddressPolicy::Internet);
    read_state(
        &directory.path().join("none.json"),
        ChainId::TESTNET,
        &mut table,
    )
    .unwrap();
    assert_eq!(table.num_nodes(), 0);
}

#[test]
fn another_networks_file_and_a_truncated_one_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nodes.json");
    let (table, _) = table_with_two_nodes();
    write_state(&path, ChainId::TESTNET, &table).unwrap();
    let mut read_table = NodeTable::new(AddressPolicy::Internet);
    assert!(matches!(
        read_state(&path, ChainId::DEVNET, &mut read_table),
        Err(StateFileError::OtherNetwork { stored }) if stored == "SNL1_TESTNET"
    ));
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(matches!(
        read_state(&path, ChainId::TESTNET, &mut read_table),
        Err(StateFileError::Malformed(_))
    ));
    assert_eq!(read_table.num_nodes(), 0);
}

#[test]
fn a_file_over_the_longest_is_refused_and_one_of_that_length_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nodes.json");
    let (table, _) = table_with_two_nodes();
    write_state(&path, ChainId::TESTNET, &table).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes.resize(usize::try_from(MAX_STATE_FILE_BYTES).unwrap(), b' ');
    fs::write(&path, &bytes).unwrap();
    let mut read_table = NodeTable::new(AddressPolicy::Internet);
    read_state(&path, ChainId::TESTNET, &mut read_table).unwrap();
    assert_eq!(read_table.num_nodes(), 1);

    let file = File::options().write(true).open(&path).unwrap();
    file.set_len(MAX_STATE_FILE_BYTES + 1).unwrap();
    let mut read_table = NodeTable::new(AddressPolicy::Internet);
    assert!(matches!(
        read_state(&path, ChainId::TESTNET, &mut read_table),
        Err(StateFileError::TooLong { num_bytes }) if num_bytes == MAX_STATE_FILE_BYTES + 1
    ));
    assert_eq!(read_table.num_nodes(), 0);
}

#[test]
fn the_longest_stored_node_is_within_its_room() {
    let one = 1_u64 << 32;
    let reliability = format!(
        r#"{{"scores":[{one},{one},{one},{one},{one}],"num_visits":{max},"num_successes":{max}}}"#,
        max = u32::MAX
    );
    let node = StoredNode {
        address: SocketAddr::from(([0xffff_u16; 8], u16::MAX)),
        last_success: u64::MAX,
        last_visit: u64::MAX,
        reliability: serde_json::from_str(&reliability).unwrap(),
    };
    let num_bytes = serde_json::to_vec(&node).unwrap().len();
    // The comma between two nodes takes one more.
    assert!(u64::try_from(num_bytes).unwrap() < MAX_STORED_NODE_BYTES);
}
