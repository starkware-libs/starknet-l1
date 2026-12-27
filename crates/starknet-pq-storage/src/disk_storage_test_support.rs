//! What the tests of the storage on disk share: opening one, and reaching the rows behind its back.

use std::path::PathBuf;

use tempfile::TempDir;

use super::{DiskStorage, or_abort};
use crate::database::{Changes, Database};
use crate::rocks_database::RocksDatabase;
use crate::table_names::TABLES;

/// The rows of one table, as key and value bytes, in the order of the keys.
pub(crate) type TableRows = Vec<(Vec<u8>, Vec<u8>)>;

impl<D: Database> DiskStorage<D> {
    /// The rows of `table`, as the database holds them.
    pub(crate) fn table_rows(&self, table: &'static str) -> TableRows {
        self.rows(table, &[], None)
            .map(|(key, row)| (key.into_vec(), row.into_vec()))
            .collect()
    }

    /// Deletes the row of `key` from `table`, to break an invariant.
    pub(crate) fn remove_row(&mut self, table: &'static str, key: &[u8]) {
        let mut changes = Changes::default();
        changes.remove(table, key);
        or_abort(table, self.database.commit(changes));
    }
}

/// The rows of every table.
pub(crate) fn every_row(
    storage: &DiskStorage<impl Database>,
) -> [(&'static str, TableRows); TABLES.len()] {
    TABLES.map(|table| (table, storage.table_rows(table)))
}

/// Where [`open`] keeps the database in `directory`.
pub(crate) fn database_path(directory: &TempDir) -> PathBuf {
    directory.path().join("database")
}

/// The storage in `directory`, created if it is not there.
pub(crate) fn open(directory: &TempDir) -> DiskStorage<RocksDatabase> {
    DiskStorage::open(database_path(directory)).unwrap()
}
