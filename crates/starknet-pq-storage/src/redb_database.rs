//! A [`Database`] in a redb database file.
//!
//! Each table is a redb table from bytes to bytes. A commit is one redb write transaction. One that
//! must survive a crash is synced to disk before the call returns, with every one before it. Any
//! other can wait until then.

use core::fmt;
use core::ops::{Bound, Deref};
use std::collections::BTreeMap;
use std::path::Path;

use redb::{
    AccessGuard, Durability, ReadOnlyTable, ReadableDatabase, ReadableTable, TableDefinition,
    WriteTransaction,
};

use crate::database::{Changes, Database, FORMAT_VERSION, KeyedRow, format_marker};
use crate::storage_engine::StorageEngine;
use crate::table_names::{CHAIN_META, FORMAT_VERSION_KEY, TABLES};

/// The most bytes redb caches of the file in memory: 256 MiB. Its own default is 1 GiB, which a
/// node under load fills and then keeps.
const CACHE_MAX_BYTES: usize = 1 << 28;

/// Why a database file could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The file could not be created or opened: an I/O error, a file that is not a redb
    /// database, or one that another process holds open.
    Database(redb::DatabaseError),
    /// The tables could not be created or read.
    Tables(redb::Error),
    /// The file marker is invalid or absent (empty `found`).
    FormatVersion { found: Vec<u8> },
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "{error}"),
            Self::Tables(error) => write!(formatter, "{error}"),
            Self::FormatVersion { found } => write!(
                formatter,
                "the storage has an incompatible format marker {found:?}, this build reads version \
                 {FORMAT_VERSION}"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

/// A redb database file.
#[derive(Debug)]
pub struct RedbDatabase {
    /// Every table by its name, in one snapshot of the last commit. They stay open until the next
    /// one, as opening a table costs more than reading a row. Before `database`, to be dropped
    /// first.
    tables: BTreeMap<&'static str, BytesTable>,
    database: redb::Database,
}

impl Database for RedbDatabase {
    const ENGINE: StorageEngine = StorageEngine::Redb;

    type Error = redb::Error;
    type OpenError = OpenError;

    fn open(path: &Path) -> Result<Self, OpenError> {
        let database = redb::Database::builder()
            .set_cache_size(CACHE_MAX_BYTES)
            .create(path)
            .map_err(OpenError::Database)?;
        if let Some(found) = create_tables(&database).map_err(OpenError::Tables)? {
            return Err(OpenError::FormatVersion { found });
        }
        let tables = open_tables(&database).map_err(OpenError::Tables)?;
        Ok(Self { tables, database })
    }

    fn row(
        &self,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<impl Deref<Target = [u8]> + use<'_>>, redb::Error> {
        Ok(self.table(table).get(key)?.map(Row))
    }

    fn rows(
        &self,
        table: &'static str,
        first_key: &[u8],
        end_key: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = Result<KeyedRow, redb::Error>> + use<'_>, redb::Error> {
        let end = end_key.map_or(Bound::Unbounded, Bound::Excluded);
        let rows = self
            .table(table)
            .range::<&[u8]>((Bound::Included(first_key), end))?;
        Ok(rows.map(|row| {
            let (key, value) = row?;
            Ok((key.value().into(), value.value().into()))
        }))
    }

    fn keys<T>(
        &self,
        table: &'static str,
        mut read: impl FnMut(&[u8]) -> T,
    ) -> Result<Vec<T>, redb::Error> {
        self.table(table)
            .iter()?
            .map(|row| Ok(read(row?.0.value())))
            .collect()
    }

    fn commit(&mut self, changes: Changes, must_survive_a_crash: bool) -> Result<(), redb::Error> {
        // The snapshot would keep the pages that this write frees from being used again.
        self.tables.clear();
        let mut transaction = begin_write(&self.database)?;
        transaction.set_durability(if must_survive_a_crash {
            Durability::Immediate
        } else {
            Durability::None
        })?;
        for (table, rows) in changes.0 {
            let mut table = transaction.open_table(definition(table))?;
            for (key, row) in rows {
                match row {
                    Some(row) => table.insert(key.as_slice(), row.as_slice())?,
                    None => table.remove(key.as_slice())?,
                };
            }
        }
        transaction.commit()?;
        self.tables = open_tables(&self.database)?;
        Ok(())
    }
}

impl RedbDatabase {
    fn table(&self, table: &str) -> &BytesTable {
        self.tables
            .get(table)
            .expect("every table is open, as no read follows a failed commit")
    }
}

type BytesTable = ReadOnlyTable<&'static [u8], &'static [u8]>;

const fn definition(table: &str) -> TableDefinition<'_, &'static [u8], &'static [u8]> {
    TableDefinition::new(table)
}

/// The tables of a database that has them all, in one snapshot.
fn open_tables(
    database: &redb::Database,
) -> Result<BTreeMap<&'static str, BytesTable>, redb::Error> {
    let snapshot = database.begin_read()?;
    TABLES
        .into_iter()
        .map(|table| Ok((table, snapshot.open_table(definition(table))?)))
        .collect()
}

/// The value of a row, as the database holds it.
struct Row(AccessGuard<'static, &'static [u8]>);

impl Deref for Row {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0.value()
    }
}

/// Creates the tables a new file lacks, so that reads never meet a missing table, and gives
/// a new file this build's format marker. `None` if the file is in this build's format, or
/// else its marker, empty if it has none: a file of another format is left as it is, and
/// nothing is created, migrated or deleted in it.
fn create_tables(database: &redb::Database) -> Result<Option<Vec<u8>>, redb::Error> {
    let transaction = begin_write(database)?;
    let is_new = transaction.list_tables()?.next().is_none()
        && transaction.list_multimap_tables()?.next().is_none();
    let marker = format_marker(FORMAT_VERSION);
    {
        let mut chain_meta = transaction.open_table(definition(CHAIN_META))?;
        if is_new {
            chain_meta.insert(FORMAT_VERSION_KEY.as_bytes(), marker.as_slice())?;
        } else {
            // Only an empty database may acquire a marker. On refusal the transaction rolls
            // back, including any table created by open_table.
            let marker_row = chain_meta.get(FORMAT_VERSION_KEY.as_bytes())?;
            let stored_marker = marker_row.as_ref().map_or(&[][..], |row| row.value());
            if stored_marker != marker {
                return Ok(Some(stored_marker.to_vec()));
            }
        }
    }
    for table in TABLES {
        transaction.open_table(definition(table))?;
    }
    transaction.commit()?;
    Ok(None)
}

/// Starts a write whose commit, if synced, also saves which pages of the file are in use. Without
/// that, an open after a crash reads the whole file, however large, to work it out again.
fn begin_write(database: &redb::Database) -> Result<WriteTransaction, redb::Error> {
    let mut transaction = database.begin_write()?;
    transaction.set_quick_repair(true);
    Ok(transaction)
}

#[cfg(test)]
#[path = "redb_database_test.rs"]
mod redb_database_test;
