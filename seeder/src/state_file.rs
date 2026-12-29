//! The nodes that answered at least once, in a JSON file, so that a restarted seeder knows the
//! network and the nodes' records. It holds public addresses of nodes and nothing of who asked.

use core::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::SocketAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};
use starknet_pq_discovery::PeerAddress;
use starknet_pq_p2p::units::ChainId;

use crate::node_table::{MAX_NODES, NodeTable, ProvenNode};
use crate::reliability::Reliability;

/// Room for one stored node with every number at its largest, which takes about 300 bytes.
const MAX_STORED_NODE_BYTES: u64 = 400;
/// The longest state file read: a full table's, with room to spare for the seeds and the chain ID.
const MAX_STATE_FILE_BYTES: u64 = MAX_STORED_NODE_BYTES * MAX_NODES as u64;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredState {
    chain_id: String,
    nodes: Vec<StoredNode>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredNode {
    address: SocketAddr,
    /// In seconds since the Unix epoch, as `last_visit` is.
    last_success: u64,
    last_visit: u64,
    reliability: Reliability,
}

/// Why the state file could not be read or written.
#[derive(Debug)]
pub enum StateFileError {
    Io(io::Error),
    /// It is longer than [`MAX_STATE_FILE_BYTES`].
    TooLong {
        num_bytes: u64,
    },
    /// It is not the JSON this seeder writes.
    Malformed(serde_json::Error),
    /// It holds the nodes of another network.
    OtherNetwork {
        stored: String,
    },
}

impl fmt::Display for StateFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "state file: {error}"),
            Self::TooLong { num_bytes } => write!(
                formatter,
                "the state file has {num_bytes} bytes, over the most of {MAX_STATE_FILE_BYTES}"
            ),
            Self::Malformed(error) => write!(formatter, "state file: {error}"),
            Self::OtherNetwork { stored } => {
                write!(formatter, "the state file is of the network {stored:?}")
            }
        }
    }
}

impl std::error::Error for StateFileError {}

impl From<io::Error> for StateFileError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for StateFileError {
    fn from(error: serde_json::Error) -> Self {
        Self::Malformed(error)
    }
}

/// Adds the nodes stored at `path` to `table`. A file that does not exist holds none. A node the
/// table's rules refuse is left out.
///
/// # Errors
///
/// See [`StateFileError`].
pub fn read_state(
    path: &Path,
    chain_id: ChainId,
    table: &mut NodeTable,
) -> Result<(), StateFileError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let num_bytes = file.metadata()?.len();
    if num_bytes > MAX_STATE_FILE_BYTES {
        return Err(StateFileError::TooLong { num_bytes });
    }
    let StoredState {
        chain_id: stored_chain_id,
        nodes,
    } = serde_json::from_reader(BufReader::new(file.take(num_bytes)))?;
    if stored_chain_id != chain_id.as_str() {
        return Err(StateFileError::OtherNetwork {
            stored: stored_chain_id,
        });
    }
    for node in nodes {
        let StoredNode {
            address,
            last_success,
            last_visit,
            reliability,
        } = node;
        table.restore(
            PeerAddress::new(address),
            ProvenNode::restored(reliability, last_success, last_visit),
        );
    }
    Ok(())
}

/// Stores the nodes of `table` that answered at least once at `path`, in place of what is there.
/// The file is written beside it and renamed, so that a crash leaves the old one or the new one.
///
/// # Errors
///
/// The file could not be written.
pub fn write_state(
    path: &Path,
    chain_id: ChainId,
    table: &NodeTable,
) -> Result<(), StateFileError> {
    let mut nodes: Vec<StoredNode> = table
        .proven_nodes()
        .map(|(address, node)| StoredNode {
            address: address.socket_addr(),
            last_success: node.last_success,
            last_visit: node.last_visit,
            reliability: node.reliability.clone(),
        })
        .collect();
    nodes.sort_unstable_by_key(|node| node.address);
    let state = StoredState {
        chain_id: chain_id.as_str().to_owned(),
        nodes,
    };
    let mut new_path = path.as_os_str().to_owned();
    new_path.push(".new");
    let mut writer = BufWriter::new(File::create(&new_path)?);
    serde_json::to_writer(&mut writer, &state)?;
    writer.flush()?;
    writer.get_ref().sync_all()?;
    fs::rename(&new_path, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "state_file_test.rs"]
mod state_file_test;
