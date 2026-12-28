//! The file a node keeps its address book in over a restart (design §1.5), as Bitcoin Core's
//! `peers.dat`.
//!
//! The file is the book's encoding, which begins with the book's key: on Unix only its owner
//! reads and writes it, and a node that stops halfway through a write leaves the file of
//! before, whole ([`write_replacing`]). The file names neither its network nor its address
//! policy.

use std::fmt::Display;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use starknet_pq_discovery::{AddressBook, AddressPolicy};
use zeroize::Zeroizing;

use crate::private_file::write_replacing;

/// The book stored at `path`, for a network of `policy`, or `None` if there is no file.
///
/// # Errors
///
/// The file could not be read, or it is not a book under `policy`
/// ([`io::ErrorKind::InvalidData`]): a node does not start on a book it cannot read, since
/// starting on an empty one would silently lose what it knew. Its operator moves the file
/// away. A book stored under another policy is refused only if it is no book under this
/// one.
pub(crate) fn load(path: &Path, policy: AddressPolicy) -> io::Result<Option<AddressBook>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let not_a_book = |reason: &dyn Display| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not an address book: {reason}", path.display()),
        )
    };
    // The file's length bounds what is read, and gives a buffer that holds all of it: the
    // bytes begin with the book's key, which a buffer that grew would leave copies of.
    let num_bytes = usize::try_from(file.metadata()?.len())
        .ok()
        .filter(|num_bytes| *num_bytes <= AddressBook::MAX_ENCODED_BYTES)
        .ok_or_else(|| {
            not_a_book(&format_args!(
                "it is longer than {} bytes",
                AddressBook::MAX_ENCODED_BYTES
            ))
        })?;
    let mut bytes = Zeroizing::new(vec![0; num_bytes]);
    file.read_exact(&mut bytes)?;
    AddressBook::decode(&bytes, policy)
        .map(Some)
        .map_err(|error| not_a_book(&error))
}

/// Writes `encoded_book` ([`AddressBook::encode`]) to `path`, in place of any file there.
///
/// # Errors
///
/// The file could not be written. The file of before, if any, is then still there.
pub(crate) fn store(path: &Path, encoded_book: &[u8]) -> io::Result<()> {
    // One node writes its data directory, so the name needs nothing of the process.
    write_replacing(path, ".tmp", encoded_book)
}

#[cfg(test)]
#[path = "address_book_file_test.rs"]
mod address_book_file_test;
