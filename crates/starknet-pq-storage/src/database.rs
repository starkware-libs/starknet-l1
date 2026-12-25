//! What [`crate::disk_storage`] asks of a database engine: rows of bytes in named tables, each table
//! in the order of its keys. A new engine implements [`Database`] and takes a name in
//! [`StorageEngine`]. Beside the format marker, which [`Database::open`] stores and checks, the rows
//! are not its concern.

use core::ops::Deref;
use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;

use crate::storage_engine::StorageEngine;

/// The version of the tables and of their row encodings, which every engine's database names in
/// its format marker.
pub const FORMAT_VERSION: u64 = 1;

/// A row with its key: the key, then the value.
pub type KeyedRow = (Box<[u8]>, Box<[u8]>);

/// A database on disk with the tables of `table_names::TABLES`.
pub trait Database: Sized {
    const ENGINE: StorageEngine;

    /// Why a read or a write failed.
    type Error: Error;

    /// Why a database could not be opened.
    type OpenError: Error;

    /// Opens the database at `path`, creating it with empty tables if it does not exist.
    ///
    /// A new database holds `format_marker(FORMAT_VERSION)` under `FORMAT_VERSION_KEY` in
    /// `chain_meta` before the call returns. One with another marker, or with rows and no marker, is
    /// refused, and its tables and rows stay as they are.
    ///
    /// # Errors
    ///
    /// The database could not be created or opened, another process holds it open, or this
    /// build does not read its format.
    fn open(path: &Path) -> Result<Self, Self::OpenError>;

    /// The row of `key` in `table`; `None` if there is none, which an empty row is not.
    ///
    /// # Errors
    ///
    /// The database could not be read.
    fn row(
        &self,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<impl Deref<Target = [u8]> + use<'_, Self>>, Self::Error>;

    /// The rows of `table` from `first_key` on and before `end_key`, or to the last one if that is
    /// `None`, in the order of the keys' bytes, a key before every longer one that starts with it.
    ///
    /// # Errors
    ///
    /// The database could not be read, at the start or at the row the error stands for.
    fn rows(
        &self,
        table: &'static str,
        first_key: &[u8],
        end_key: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = Result<KeyedRow, Self::Error>> + use<'_, Self>, Self::Error>;

    /// What `read` makes of each key of `table`, in the order of the keys, without a read of the
    /// rows' values.
    ///
    /// # Errors
    ///
    /// The database could not be read.
    fn keys<T>(
        &self,
        table: &'static str,
        read: impl FnMut(&[u8]) -> T,
    ) -> Result<Vec<T>, Self::Error>;

    /// Applies `changes` whole or not at all, also across a crash. If `must_survive_a_crash`, the
    /// changes and all those committed before them are on disk when the call returns. Changes that
    /// need not survive one may be lost to it, but only with all those committed after them.
    ///
    /// # Errors
    ///
    /// The write failed. Whether the changes are on disk is not known, and the database must not be
    /// used again.
    fn commit(&mut self, changes: Changes, must_survive_a_crash: bool) -> Result<(), Self::Error>;
}

/// The rows a write stores or removes, by table, then by key: the row to store, or `None` to
/// remove it.
#[derive(Debug, Default)]
pub struct Changes(pub(crate) BTreeMap<&'static str, BTreeMap<Vec<u8>, Option<Vec<u8>>>>);

impl Changes {
    pub(crate) fn insert(&mut self, table: &'static str, key: impl Into<Vec<u8>>, row: Vec<u8>) {
        self.set(table, key, Some(row));
    }

    pub(crate) fn remove(&mut self, table: &'static str, key: impl Into<Vec<u8>>) {
        self.set(table, key, None);
    }

    pub(crate) fn set(
        &mut self,
        table: &'static str,
        key: impl Into<Vec<u8>>,
        row: Option<Vec<u8>>,
    ) {
        self.0.entry(table).or_default().insert(key.into(), row);
    }
}

/// The file signature and the version of the format, which a database stores in its first write.
pub(crate) fn format_marker(version: u64) -> [u8; 12] {
    let mut marker = [0; 12];
    marker[..4].copy_from_slice(b"SNPQ");
    marker[4..].copy_from_slice(&version.to_be_bytes());
    marker
}

#[cfg(test)]
#[path = "database_test.rs"]
mod database_test;
