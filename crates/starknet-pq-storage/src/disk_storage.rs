//! What the storages on disk share: how a node opens one, and how their rows are read whatever
//! the engine.

use core::fmt;
use std::error::Error;
use std::path::Path;

use starknet_pq_ledger_core::encoding::{DecodeError, Reader, decode_exact};
use starknet_pq_ledger_core::{Authorization, DIGEST_BYTES, RoleLists};
use starknet_pq_p2p::hash::{BlockHash, TxHash};
use starknet_pq_p2p::storage::Storage;
use starknet_pq_p2p::units::Height;
use tracing::error;

use crate::connect_write_durations::ConnectWriteDurations;
use crate::storage_engine::StorageEngine;
use crate::table_names::TXS;
use crate::table_rows::decode_proven_mark;

/// The version of the tables and of their row encodings, which every engine's database names in
/// its format marker.
pub const FORMAT_VERSION: u64 = 1;

/// The bytes of a `transfer_status` key: a transaction hash and a block hash.
pub(crate) const TRANSFER_STATUS_KEY_BYTES: usize = 2 * DIGEST_BYTES;

/// A [`Storage`] whose tables are on disk.
pub trait DiskStorage: Storage + Sized {
    const ENGINE: StorageEngine;

    /// Why a database could not be opened.
    type OpenError: Error;

    /// Opens the database at `path`, creating it with empty tables if it does not exist.
    ///
    /// # Errors
    ///
    /// The database could not be created or opened, another process holds it open, or this
    /// build does not read its format.
    fn open(path: impl AsRef<Path>) -> Result<Self, Self::OpenError>;

    /// How long this database's writes that connect a block took: a reader for the process,
    /// to take before the node gets the storage.
    fn connect_write_durations(&self) -> ConnectWriteDurations;

    /// Binds the database to a network: the first call stores `params`, the caller's description
    /// of everything a chain depends on that the tables do not hold themselves, and every
    /// later call, on this open or a later one, must give the same bytes.
    ///
    /// # Errors
    ///
    /// The database is bound to other parameters.
    fn bind_to_network(&mut self, params: &[u8]) -> Result<(), OtherNetwork>;
}

/// The database holds the chain of a network with other parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherNetwork {
    /// The parameters the database was first bound to.
    pub stored: Vec<u8>,
}

/// The file signature and the version of the format, which a database stores in its first write.
pub(crate) fn format_marker(version: u64) -> [u8; 12] {
    let mut marker = [0; 12];
    marker[..4].copy_from_slice(b"SNPQ");
    marker[4..].copy_from_slice(&version.to_be_bytes());
    marker
}

pub(crate) fn proven_mark(bytes: &[u8]) -> Option<BlockHash> {
    or_abort(TXS, decode_proven_mark(bytes))
}

pub(crate) fn signatures(bytes: &[u8]) -> Option<RoleLists<Authorization>> {
    proven_mark(bytes)
        .is_none()
        .then(|| or_abort(TXS, decode_exact(bytes)))
}

pub(crate) fn or_abort<T, E: fmt::Display>(doing: &str, result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            error!(target: "storage", %error, "storage failed on {doing}; aborting");
            std::process::abort()
        }
    }
}

/// The height of the block whose disconnection leaves a head at `new_head_height`.
pub(crate) fn disconnected_height(new_head_height: Height) -> Height {
    let height = new_head_height.0.checked_add(1);
    Height(height.expect("the disconnected block was one above its parent"))
}

/// The `transfer_status` key of the entry of block `block_hash` for the transfer `tx_hash`
/// requested: the transaction's hash, then the block's hash, so that one transfer's entries are one
/// range.
pub(crate) fn transfer_status_key(
    tx_hash: TxHash,
    block_hash: BlockHash,
) -> [u8; TRANSFER_STATUS_KEY_BYTES] {
    let mut key = [0; TRANSFER_STATUS_KEY_BYTES];
    key[..32].copy_from_slice(tx_hash.as_bytes());
    key[32..].copy_from_slice(block_hash.as_bytes());
    key
}

/// A whole key or row, decoded.
pub(crate) fn decoded<T, E: From<DecodeError> + fmt::Display>(
    table: &str,
    bytes: &[u8],
    decode: impl FnOnce(&mut Reader<'_>) -> Result<T, E>,
) -> T {
    let mut reader = Reader::new(bytes);
    let row = decode(&mut reader).and_then(|row| match reader.remaining_len() {
        0 => Ok(row),
        num_bytes => Err(DecodeError::TrailingBytes { num_bytes }.into()),
    });
    or_abort(table, row)
}

#[cfg(test)]
#[path = "disk_storage_test_support.rs"]
pub(crate) mod disk_storage_test_support;

#[cfg(test)]
#[path = "disk_storage_test.rs"]
mod disk_storage_test;
