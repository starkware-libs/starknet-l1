//! The file a node keeps its anchors in over a restart (design §1.5), as Bitcoin Core's
//! `anchors.dat`: the addresses of the peers it was connected to for blocks alone when it
//! stopped, which it dials first when it starts again. A node whose address book was filled
//! with an attacker's addresses while it was down then still reaches peers it chose before.
//!
//! The file is a `u32` count, at most [`MAX_ANCHORS`], and that many addresses.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use starknet_pq_discovery::PeerAddress;
use starknet_pq_ledger_core::{DecodeError, Reader, decode_list, encode_list};

use crate::private_file::write_replacing;

/// The most anchors a file holds, which is Bitcoin Core's and the number of connections for
/// blocks alone a node keeps by default.
pub(crate) const MAX_ANCHORS: usize = 2;

/// The most bytes of a file of anchors: the count and the most anchors, each of the most
/// bytes of an address.
// A widening in a constant expression, where `From` is not available.
const MAX_FILE_BYTES: u64 = (4 + MAX_ANCHORS * PeerAddress::MAX_ENCODED_BYTES) as u64;

/// The anchors stored at `path`, which is removed: a node that cannot stay up on its anchors
/// does not dial them at every start. An empty list if there is no file.
///
/// # Errors
///
/// The file could not be read or removed, or it is not a list of anchors
/// ([`io::ErrorKind::InvalidData`]), in which case it is left for the operator to look at
/// and move away.
pub(crate) fn take(path: &Path) -> io::Result<Vec<PeerAddress>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    // No more is read than a list of anchors takes, and one byte that shows the file is
    // longer, which the decoding then refuses as a byte after the list.
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    let anchors = decode(&bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a list of anchors: {error}", path.display()),
        )
    })?;
    fs::remove_file(path)?;
    Ok(anchors)
}

/// Writes `anchors`, at most [`MAX_ANCHORS`], to `path`, in place of any file there.
///
/// # Errors
///
/// The file could not be written. The file of before, if any, is then still there.
pub(crate) fn store(path: &Path, anchors: &[PeerAddress]) -> io::Result<()> {
    let mut bytes = Vec::new();
    encode_list(anchors, &mut bytes);
    // One node writes its data directory, so the name needs nothing of the process.
    write_replacing(path, ".tmp", &bytes)
}

fn decode(bytes: &[u8]) -> Result<Vec<PeerAddress>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let anchors = decode_list(&mut reader, "anchors", MAX_ANCHORS)?;
    reader.finish()?;
    Ok(anchors)
}

#[cfg(test)]
#[path = "anchors_file_test.rs"]
mod anchors_file_test;
