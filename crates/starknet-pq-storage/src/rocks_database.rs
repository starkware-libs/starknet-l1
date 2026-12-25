//! A [`Database`] in a RocksDB database directory.
//!
//! Each table is a column family. A commit is one RocksDB batch: one record of the write-ahead log,
//! whatever number of tables it changes, synced to disk before the call returns. It is applied whole
//! or not at all, also across a crash, and a crash takes back no call that returned.
//!
//! RocksDB's own transactions are not used: a `TransactionDB` can lose synced writes. When a crash
//! tears the first record of a log file, it keeps that file, and stops at the torn record again at
//! every later open, before the files written since.
//!
//! An open after a crash replays the log up to its last whole record. Damage that the disk does to
//! the log later is outside this promise. RocksDB's checksums find most of it. The replay then ends
//! there too, so the database opens as it was after an earlier call, which only RocksDB's own `LOG`
//! file tells, or the open fails, if a table's files hold rows from after the damage.
//!
//! RocksDB keeps a deleted row in its files, under a marker, until it merges them, and a search
//! steps over each one it meets. The blocks delete the queue of delayed transfers at its front, so
//! a search from the least key would step over every row released lately. The database remembers
//! the queue's first key instead, and no search of the queue starts before it.

use core::fmt;
use core::ops::Deref;
use std::fs;
use std::io::ErrorKind;
use std::iter;
use std::path::Path;

use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, DB, DBCompressionType,
    IteratorMode, Options, ReadOptions, WriteBatch, WriteOptions,
};

use crate::database::{Changes, Database, FORMAT_VERSION, KeyedRow, format_marker};
use crate::storage_engine::StorageEngine;
use crate::table_names::{CHAIN_META, DELAYED_TRANSFERS, FORMAT_VERSION_KEY, TABLES};

/// The file that says which of its files a RocksDB database is made of. It is there from the
/// creation on, before any file of rows.
const CURRENT_FILE: &str = "CURRENT";

const MIB: usize = 1 << 20;
/// The most bytes of the tables' files kept in memory, their indexes and filters included.
const CACHE_MAX_BYTES: usize = 256 * MIB;
/// The most bytes of written rows kept in memory until they go to the tables' files.
const WRITE_BUFFERS_MAX_BYTES: usize = 128 * MIB;
/// The most bytes of the write-ahead log, which an open replays.
const WRITE_AHEAD_LOG_MAX_BYTES: u64 = 256 << 20;
/// The most files of the database kept open at once, below a process's usual limit of 1024.
const MAX_OPEN_FILES: i32 = 512;
/// The size at which RocksDB starts a new `LOG`, the text file it reports its work in, and how
/// many of these files it keeps.
const LOG_FILE_MAX_BYTES: usize = 16 * MIB;
const MAX_LOG_FILES: usize = 4;

/// Why a database directory could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The database could not be created or opened: an I/O error, a damaged database, or one that
    /// another process holds open.
    Database(rocksdb::Error),
    /// The marker of the format is another one, or absent (empty `found`).
    FormatVersion { found: Vec<u8> },
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "{error}"),
            Self::FormatVersion { found } => write!(
                formatter,
                "the storage has an incompatible format marker {found:?}, this build reads version \
                 {FORMAT_VERSION}"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

/// A RocksDB database directory.
#[derive(Debug)]
pub struct RocksDatabase {
    database: DB,
    /// The first key of `delayed_transfers`, `None` if the table is empty. A search at `open` finds
    /// it, and `commit`, the only place that writes to the database, keeps it.
    queue_start: Option<Vec<u8>>,
}

impl Database for RocksDatabase {
    const ENGINE: StorageEngine = StorageEngine::RocksDb;

    type Error = rocksdb::Error;
    type OpenError = OpenError;

    fn open(path: &Path) -> Result<Self, OpenError> {
        let mut options = database_options();
        if path.join(CURRENT_FILE).try_exists().unwrap_or(true) {
            let tables = DB::list_cf(&options, path).map_err(OpenError::Database)?;
            // Only read, so a database that is refused keeps its data as it is, and only RocksDB's
            // own `LOG` files change: the open below creates the tables that are missing.
            let database = DB::open_cf_for_read_only(&options, path, &tables, false)
                .map_err(OpenError::Database)?;
            check_format(&database, &tables)?;
        } else {
            options.create_if_missing(!holds_row_files(path));
        }
        let cache = Cache::new_lru_cache(CACHE_MAX_BYTES);
        let tables = TABLES.map(|table| ColumnFamilyDescriptor::new(table, table_options(&cache)));
        let mut database = Self {
            database: DB::open_cf_descriptors(&options, path, tables)
                .map_err(OpenError::Database)?,
            queue_start: None,
        };
        database.queue_start = database.first_queue_key(&[]).map_err(OpenError::Database)?;
        // Only a new database has no marker yet.
        let is_new = database
            .row(CHAIN_META, FORMAT_VERSION_KEY.as_bytes())
            .map_err(OpenError::Database)?
            .is_none();
        if is_new {
            let mut changes = Changes::default();
            let marker = format_marker(FORMAT_VERSION);
            changes.insert(CHAIN_META, FORMAT_VERSION_KEY, marker.to_vec());
            database
                .commit(changes, true)
                .map_err(OpenError::Database)?;
        }
        Ok(database)
    }

    fn row(
        &self,
        table: &'static str,
        key: &[u8],
    ) -> Result<Option<impl Deref<Target = [u8]> + use<'_>>, rocksdb::Error> {
        self.database.get_pinned_cf(self.table(table), key)
    }

    fn rows(
        &self,
        table: &'static str,
        first_key: &[u8],
        end_key: Option<&[u8]>,
    ) -> Result<impl Iterator<Item = Result<KeyedRow, rocksdb::Error>> + use<'_>, rocksdb::Error>
    {
        let first_key = if table == DELAYED_TRANSFERS {
            self.queue_start
                .as_deref()
                .map(|queue_start| queue_start.max(first_key))
        } else {
            Some(first_key)
        };
        Ok(first_key
            .map(|first_key| self.search(table, first_key, end_key))
            .into_iter()
            .flatten())
    }

    fn keys<T>(
        &self,
        table: &'static str,
        mut read: impl FnMut(&[u8]) -> T,
    ) -> Result<Vec<T>, rocksdb::Error> {
        let mut rows = self.database.raw_iterator_cf(self.table(table));
        rows.seek_to_first();
        let mut keys = Vec::new();
        while let Some(key) = rows.key() {
            keys.push(read(key));
            rows.next();
        }
        rows.status()?;
        Ok(keys)
    }

    /// Every write is synced, also one that need not survive a crash: the sync is what keeps the
    /// writes in order, as the pages of an unsynced log may reach the disk in any order.
    fn commit(
        &mut self,
        changes: Changes,
        _must_survive_a_crash: bool,
    ) -> Result<(), rocksdb::Error> {
        let first_queue_change = changes
            .0
            .get(DELAYED_TRANSFERS)
            .and_then(|rows| rows.keys().next())
            .cloned();
        let mut batch = WriteBatch::default();
        for (table, rows) in changes.0 {
            let table = self.table(table);
            for (key, row) in rows {
                match row {
                    Some(row) => batch.put_cf(table, key, row),
                    None => batch.delete_cf(table, key),
                }
            }
        }
        let mut options = WriteOptions::default();
        options.set_sync(true);
        self.database.write_opt(batch, &options)?;
        if let Some(changed_key) = first_queue_change {
            // No row is before the earlier of the old start and the first key changed.
            let from = match self.queue_start.take() {
                Some(queue_start) => queue_start.min(changed_key),
                None => changed_key,
            };
            self.queue_start = self.first_queue_key(&from)?;
        }
        Ok(())
    }
}

impl RocksDatabase {
    fn table(&self, table: &str) -> &ColumnFamily {
        self.database
            .cf_handle(table)
            .expect("every table is created or opened with the database")
    }

    /// The rows of `table` from `first_key` on and before `end_key`, whatever `queue_start` is.
    /// Each is looked for when it is asked for. RocksDB's own iterator looks for the next row when
    /// it gives one, over every deleted row between them.
    fn search(
        &self,
        table: &str,
        first_key: &[u8],
        end_key: Option<&[u8]>,
    ) -> impl Iterator<Item = Result<KeyedRow, rocksdb::Error>> + use<'_> {
        let mut options = ReadOptions::default();
        options.set_iterate_lower_bound(first_key);
        if let Some(end_key) = end_key {
            options.set_iterate_upper_bound(end_key);
        }
        let mut rows = self
            .database
            .raw_iterator_cf_opt(self.table(table), options);
        let mut is_first = true;
        iter::from_fn(move || {
            if is_first {
                rows.seek_to_first();
                is_first = false;
            } else {
                rows.next();
            }
            match rows.item() {
                Some((key, row)) => Some(Ok((key.into(), row.into()))),
                None => rows.status().err().map(Err),
            }
        })
    }

    /// The first key of `delayed_transfers` that is not before `from`.
    fn first_queue_key(&self, from: &[u8]) -> Result<Option<Vec<u8>>, rocksdb::Error> {
        let mut rows = self.database.raw_iterator_cf(self.table(DELAYED_TRANSFERS));
        rows.seek(from);
        rows.status()?;
        Ok(rows.key().map(<[u8]>::to_vec))
    }
}

/// Checks that `database`, whose tables are `tables`, has this build's format marker, or no row at
/// all. The marker is the first row written, so a database without a row is a new one, whose
/// creation a crash may have stopped between two tables.
///
/// # Errors
///
/// The database is in another format than this build's, or could not be read.
fn check_format(database: &DB, tables: &[String]) -> Result<(), OpenError> {
    if let Some(chain_meta) = database.cf_handle(CHAIN_META)
        && let Some(found) = database
            .get_cf(chain_meta, FORMAT_VERSION_KEY.as_bytes())
            .map_err(OpenError::Database)?
    {
        return if found == format_marker(FORMAT_VERSION) {
            Ok(())
        } else {
            Err(OpenError::FormatVersion { found })
        };
    }
    for table in tables {
        let table = database
            .cf_handle(table)
            .expect("the database was opened with these tables");
        if let Some(first_row) = database.iterator_cf(table, IteratorMode::Start).next() {
            first_row.map_err(OpenError::Database)?;
            return Err(OpenError::FormatVersion { found: Vec::new() });
        }
    }
    Ok(())
}

/// Whether the directory `path` holds files of rows: of a table or of the write-ahead log. Without
/// [`CURRENT_FILE`] RocksDB takes such a directory for an empty one too, creates a database in it
/// and deletes these files. A directory that cannot be read counts as one that holds them.
fn holds_row_files(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.any(|entry| {
            entry.map_or(true, |entry| {
                let path = entry.path();
                path.extension()
                    .is_some_and(|extension| extension == "sst" || extension == "log")
            })
        }),
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

fn database_options() -> Options {
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    // An open fails if an older file of the write-ahead log is missing or cut short, where it
    // would else replay the files after it.
    options.set_track_and_verify_wals_in_manifest(true);
    options.set_db_write_buffer_size(WRITE_BUFFERS_MAX_BYTES);
    options.set_max_total_wal_size(WRITE_AHEAD_LOG_MAX_BYTES);
    options.set_max_open_files(MAX_OPEN_FILES);
    options.set_max_log_file_size(LOG_FILE_MAX_BYTES);
    options.set_keep_log_file_num(MAX_LOG_FILES);
    options
}

fn table_options(cache: &Cache) -> Options {
    let mut blocks = BlockBasedOptions::default();
    blocks.set_block_cache(cache);
    blocks.set_cache_index_and_filter_blocks(true);
    // A block's transactions are looked up before they are stored, and most are new: the
    // filters, of 10 bits a key, answer that without a read of the disk.
    blocks.set_bloom_filter(10.0, false);
    let mut options = Options::default();
    options.set_compression_type(DBCompressionType::Lz4);
    options.set_block_based_table_factory(&blocks);
    options
}

#[cfg(test)]
#[path = "rocks_database_test.rs"]
mod rocks_database_test;
