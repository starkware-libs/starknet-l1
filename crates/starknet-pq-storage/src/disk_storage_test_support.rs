//! What the tests of the storages on disk share: running one test on every engine, and reaching
//! the rows behind a storage's back.

use tempfile::TempDir;

use super::{DiskStorage, or_abort};
use crate::database::{Changes, Database};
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
        or_abort(table, self.database.commit(changes, true));
    }
}

/// The rows of every table.
pub(crate) fn every_row(
    storage: &DiskStorage<impl Database>,
) -> [(&'static str, TableRows); TABLES.len()] {
    TABLES.map(|table| (table, storage.table_rows(table)))
}

/// The storage in `directory`, created if it is not there.
pub(crate) fn open<D: Database>(directory: &TempDir) -> DiskStorage<D> {
    DiskStorage::open(directory.path().join(D::ENGINE.database_name())).unwrap()
}

/// Runs each named test, a function generic over its [`Database`], once per engine: as
/// `on_redb::<test>` and as `on_rocksdb::<test>`.
macro_rules! on_every_engine {
    ($($(#[$attribute:meta])* $test:ident,)*) => {
        mod on_redb {
            $(
                #[test]
                $(#[$attribute])*
                fn $test() {
                    super::$test::<crate::redb_database::RedbDatabase>();
                }
            )*
        }
        mod on_rocksdb {
            $(
                #[test]
                $(#[$attribute])*
                fn $test() {
                    super::$test::<crate::rocks_database::RocksDatabase>();
                }
            )*
        }
    };
}
pub(crate) use on_every_engine;
