use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::net::Ipv4Addr;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Command;

use rocksdb::DEFAULT_COLUMN_FAMILY_NAME;
use rocksdb::statistics::Ticker;
use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::{TableRows, TestStorage, every_row, open};
use crate::redb_storage::redb_storage_test::{
    block, floors, leftover_from, pieces_of, proven_chain_writes, prunable_reads,
    prune_whole_block, signed_tx, store_block, stored_chain, transaction, writes,
};

impl TestStorage for RocksStorage {
    fn table_rows(&self, table: &str) -> TableRows {
        self.database
            .iterator_cf(self.table(table), IteratorMode::Start)
            .map(|row| {
                let (key, value) = row.unwrap();
                (key.into_vec(), value.into_vec())
            })
            .collect()
    }

    fn remove_row(&mut self, table: &str, key: &[u8]) {
        self.database.delete_cf(self.table(table), key).unwrap();
    }
}

fn database_path(directory: &TempDir) -> PathBuf {
    directory.path().join(RocksStorage::ENGINE.database_name())
}

/// The files of the write-ahead log, the oldest first.
fn log_files(directory: &TempDir) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(database_path(directory))
        .unwrap()
        .map(|file| file.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect();
    // A name is a number of a fixed width.
    paths.sort();
    paths
}

fn newest_log(directory: &TempDir) -> PathBuf {
    log_files(directory).pop().unwrap()
}

/// A copy of the files of a database still open: what a killed process leaves.
fn copy_of_files(directory: &TempDir) -> TempDir {
    let copy = TempDir::new().unwrap();
    fs::create_dir(database_path(&copy)).unwrap();
    for file in fs::read_dir(database_path(directory)).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), database_path(&copy).join(file.file_name())).unwrap();
    }
    copy
}

fn shorten(file: &Path, num_bytes: u64) {
    File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(num_bytes)
        .unwrap();
}

/// What a crash or a damaged disk does to the log from a byte on.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// The bytes from there on never reached the disk.
    Cut,
    /// The file grew, and the disk did not get the bytes from there on.
    Zeros,
    /// One bit there is another one.
    FlippedBit,
}

impl Damage {
    fn apply(self, log_bytes: &mut Vec<u8>, position: usize) {
        match self {
            Self::Cut => log_bytes.truncate(position),
            Self::Zeros => log_bytes[position..].fill(0),
            Self::FlippedBit => log_bytes[position] ^= 1,
        }
    }
}

/// The scripts of writes that use every op, and a block whose record in the log takes several
/// of the log's 32 KiB pages.
fn scripted_writes() -> Vec<Vec<WriteOp>> {
    let (_, stored) = block(BlockHash::from([7; 32]), 1, 0);
    let transactions = (0..6)
        .map(|nonce| signed_tx(transaction(1, nonce)))
        .collect();
    let mut scripted_writes = writes();
    scripted_writes.push(vec![store_block(stored, transactions)]);
    scripted_writes.extend(proven_chain_writes());
    scripted_writes
}

/// A write is in every table or in none, and never there without those before it, wherever a
/// crash cuts the log.
#[test]
fn a_damaged_log_opens_at_the_last_whole_write() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<RocksStorage>(&directory);
    check_damaged_logs(&directory, &mut storage, scripted_writes());
}

/// The same when the rows of one table are already in a file of their own, while the rows that
/// the same writes put in the other tables are only in an older log.
#[test]
fn a_damaged_log_opens_at_the_last_whole_write_after_one_table_left_the_log() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<RocksStorage>(&directory);
    let mut first_writes = scripted_writes();
    let last_writes = first_writes.split_off(5);
    for ops in first_writes {
        storage.write(ops);
    }
    storage.database.flush_cf(storage.table(TXS)).unwrap();
    assert_eq!(log_files(&directory).len(), 2);
    check_damaged_logs(&directory, &mut storage, last_writes);
}

/// A piece of a block the pruning pass takes is a write like any other, in every table or in
/// none: a crash that cuts the log inside one leaves the piece before it whole, with what it
/// left to do.
#[test]
fn a_damaged_log_opens_at_the_last_whole_piece_of_a_pruned_block() {
    let (directory, mut storage, blocks) = stored_chain::<RocksStorage>(1, 3);
    check_damaged_logs(&directory, &mut storage, pieces_of(&blocks[1]).into());
}

/// A pruning write is synced like every write, so a process killed between the pieces of a block
/// leaves the first piece, and the storage opened on its files takes the rest: it then holds
/// the same rows as one the block was pruned from in a single write.
#[test]
fn a_kill_between_the_pieces_of_a_pruned_block_keeps_the_first_piece_and_what_it_left() {
    let (directory, mut killed, blocks) = stored_chain::<RocksStorage>(1, 3);
    let (_whole_directory, mut whole, _) = stored_chain::<RocksStorage>(1, 3);
    let first = &blocks[1];
    let block_hashes = [blocks[0].block_hash, first.block_hash];
    let [first_piece, second_piece] = pieces_of(first);

    killed.write(first_piece);
    let files_left = copy_of_files(&directory);
    let mut reopened = open::<RocksStorage>(&files_left);
    assert_eq!(
        prunable_reads(&reopened, &first.entries, &block_hashes),
        prunable_reads(&killed, &first.entries, &block_hashes)
    );
    assert_eq!(reopened.prune_leftover(), Some(leftover_from(first, 1)));
    assert_eq!(reopened.block_txs(first.block_hash), None);
    assert!(!reopened.has_entry(&first.entries[0]));
    assert!(reopened.has_entry(&first.entries[1]));

    reopened.write(second_piece);
    let moved_floors = WriteOp::SetPruneFloors {
        floors: floors(2, 2),
    };
    whole.write([prune_whole_block(first), vec![moved_floors]].concat());
    assert_eq!(reopened.prune_leftover(), None);
    assert_eq!(every_row(&reopened), every_row(&whole));
}

/// Gives `writes` to `storage`, in `directory`, then opens copies of its files with the newest
/// log damaged inside the record of each write.
fn check_damaged_logs(directory: &TempDir, storage: &mut RocksStorage, writes: Vec<Vec<WriteOp>>) {
    // Where the log ends after each write, and the rows at that point.
    let state = |storage: &RocksStorage| {
        let log_bytes = fs::read(newest_log(directory)).unwrap();
        (log_bytes.len(), every_row(storage))
    };
    let mut states = vec![state(storage)];
    for ops in writes {
        storage.write(ops);
        states.push(state(storage));
    }
    let whole_log = fs::read(newest_log(directory)).unwrap();
    let rows_with_log = |log_bytes: &[u8]| {
        let copy = copy_of_files(directory);
        fs::write(newest_log(&copy), log_bytes).unwrap();
        every_row(&open::<RocksStorage>(&copy))
    };
    for write in states.windows(2) {
        let [(start, rows_before), (end, rows_after)] = write else {
            unreachable!("a window of 2")
        };
        let record = *start..*end;
        let middle = start.midpoint(*end);
        for (damage, position) in [
            (Damage::Cut, middle),
            (Damage::Cut, end - 1),
            (Damage::Zeros, *start),
            (Damage::Zeros, middle),
            (Damage::FlippedBit, middle),
        ] {
            let mut log_bytes = whole_log.clone();
            damage.apply(&mut log_bytes, position);
            // The zeros may stand where zeros were: then the write is still whole.
            let is_whole = log_bytes.get(record.clone()) == whole_log.get(record.clone());
            let expected = if is_whole { rows_after } else { rows_before };
            assert!(
                rows_with_log(&log_bytes) == *expected,
                "{damage:?} at {position} of the write in {record:?}"
            );
        }
        assert!(rows_with_log(&whole_log[..*end]) == *rows_after);
    }
}

/// After a crash cut the record of the last write, the storage takes writes again, and every
/// later open finds them, wherever the cut is. Also where the record is the first of its log:
/// that of a new database, and the first after every table left the log.
#[test]
fn a_storage_opened_on_a_cut_log_keeps_its_next_writes() {
    let new_database = TempDir::new().unwrap();
    let new_storage = open::<RocksStorage>(&new_database);
    check_writes_after_a_cut(&new_database, 0);
    drop(new_storage);

    let directory = TempDir::new().unwrap();
    let mut storage = open::<RocksStorage>(&directory);
    let [first, second, third, ..] = <[Vec<WriteOp>; 9]>::try_from(writes()).unwrap();
    storage.write(first);
    let start = fs::metadata(newest_log(&directory)).unwrap().len();
    storage.write(second);
    check_writes_after_a_cut(&directory, start);

    for table in TABLES {
        storage.database.flush_cf(storage.table(table)).unwrap();
    }
    assert_eq!(fs::metadata(newest_log(&directory)).unwrap().len(), 0);
    storage.write(third);
    check_writes_after_a_cut(&directory, 0);
}

/// Cuts the last record of the newest log of the database in `directory`, which starts at byte
/// `start`, then writes to the storage and opens it twice more.
fn check_writes_after_a_cut(directory: &TempDir, start: u64) {
    let end = fs::metadata(newest_log(directory)).unwrap().len();
    for num_bytes in [start + 1, start.midpoint(end), end - 1] {
        let copy = copy_of_files(directory);
        shorten(&newest_log(&copy), num_bytes);
        let mut storage = open::<RocksStorage>(&copy);
        for ops in proven_chain_writes() {
            storage.write(ops);
        }
        let expected = every_row(&storage);
        drop(storage);
        for _ in 0..2 {
            assert!(
                every_row(&open::<RocksStorage>(&copy)) == expected,
                "cut at {num_bytes} of the record in {start}..{end}"
            );
        }
    }
}

/// The open fails when an older file of the log, which may hold the only copy of a write, is gone or
/// cut short. It does not skip to the files after it.
#[test]
fn a_missing_or_short_older_log_is_refused() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<RocksStorage>(&directory);
    for ops in writes() {
        storage.write(ops);
        storage.database.flush_cf(storage.table(TXS)).unwrap();
    }
    let num_older_logs = log_files(&directory).len() - 1;
    assert!(num_older_logs > 0);
    for is_removed in [true, false] {
        let copy = copy_of_files(&directory);
        let older_log = &log_files(&copy)[num_older_logs - 1];
        if is_removed {
            fs::remove_file(older_log).unwrap();
        } else {
            shorten(older_log, fs::metadata(older_log).unwrap().len() - 1);
        }
        let error = RocksStorage::open(database_path(&copy)).unwrap_err();
        assert!(matches!(error, OpenError::Database(_)), "{error}");
    }
}

/// Whatever its size, a write is one record of the log, which is synced when the call returns.
#[test]
fn a_write_is_one_synced_record() {
    let directory = TempDir::new().unwrap();
    let mut options = database_options();
    options.enable_statistics();
    let cache = Cache::new_lru_cache(MIB);
    let database = DB::open_cf_descriptors(
        &options,
        database_path(&directory),
        TABLES.map(|table| ColumnFamilyDescriptor::new(table, table_options(&cache))),
    )
    .unwrap();
    let mut storage = RocksStorage {
        database,
        connect_write_durations: ConnectWriteDurations::default(),
    };
    let num_records_and_syncs = || {
        [Ticker::WriteWithWal, Ticker::WalFileSynced].map(|ticker| options.get_ticker_count(ticker))
    };
    let scores = |num_scores: u32| -> Vec<WriteOp> {
        (0..num_scores)
            .map(|index| WriteOp::PutScore {
                ip: Ipv4Addr::from(index).into(),
                score: 1,
            })
            .collect()
    };
    // Also a write of scores alone, and one of more rows than a full block's.
    for ops in scripted_writes()
        .into_iter()
        .chain([scores(1), scores(10_000)])
    {
        let [num_records, num_syncs] = num_records_and_syncs();
        storage.write(ops);
        assert_eq!(num_records_and_syncs(), [num_records + 1, num_syncs + 1]);
    }
}

/// Uses `PendingWrite` directly: no list of ops removes a row and then reads it.
#[test]
fn a_write_reads_the_row_it_removed_as_absent() {
    let directory = TempDir::new().unwrap();
    let storage = open::<RocksStorage>(&directory);
    let read = |write: &PendingWrite<'_>| write.read(TXS, b"key", <[u8]>::to_vec).unwrap();
    let mut write = PendingWrite::new(&storage);
    write.insert(TXS, b"key", b"stored".to_vec());
    write.commit().unwrap();

    let mut write = PendingWrite::new(&storage);
    assert_eq!(read(&write), Some(b"stored".to_vec()));
    write.remove(TXS, b"key");
    assert_eq!(read(&write), None);
    write.insert(TXS, b"key", b"again".to_vec());
    assert_eq!(read(&write), Some(b"again".to_vec()));
    write.remove(TXS, b"key");
    write.commit().unwrap();
    assert_eq!(read(&PendingWrite::new(&storage)), None);
}

/// A panic would end only the task that reads, and the node would run on. The test runs itself again
/// in a process of its own, which reads the damaged key.
#[test]
fn a_key_of_the_wrong_length_aborts_the_process() {
    const DATABASE_PATH: &str = "SPQ_TEST_DATABASE_PATH";
    if let Some(path) = env::var_os(DATABASE_PATH) {
        RocksStorage::open(Path::new(&path))
            .unwrap()
            .checkpoint_heights();
        return;
    }
    let directory = TempDir::new().unwrap();
    let storage = open::<RocksStorage>(&directory);
    let checkpoints = storage.table(CHECKPOINTS);
    storage.database.put_cf(checkpoints, b"short", b"").unwrap();
    drop(storage);
    let output = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "rocks_storage::rocks_storage_test::a_key_of_the_wrong_length_aborts_the_process",
        ])
        .env(DATABASE_PATH, database_path(&directory))
        .output()
        .unwrap();
    let sigabrt = 6;
    assert_eq!(output.status.signal(), Some(sigabrt), "{output:?}");
}

/// RocksDB alone would create a new database in the directory and delete the rows' files.
#[test]
fn a_database_without_its_current_file_is_refused_at_every_open_and_keeps_its_rows() {
    // Rows in the log alone, and rows in the tables' files.
    for is_flushed in [false, true] {
        let directory = TempDir::new().unwrap();
        let mut storage = open::<RocksStorage>(&directory);
        for ops in scripted_writes() {
            storage.write(ops);
        }
        if is_flushed {
            for table in TABLES {
                storage.database.flush_cf(storage.table(table)).unwrap();
            }
        }
        let expected = every_row(&storage);
        drop(storage);
        let current_file = database_path(&directory).join(CURRENT_FILE);
        let current_file_bytes = fs::read(&current_file).unwrap();
        fs::remove_file(&current_file).unwrap();
        let files = files_and_sizes(&directory);
        for _ in 0..2 {
            let error = RocksStorage::open(database_path(&directory)).unwrap_err();
            assert!(matches!(error, OpenError::Database(_)), "{error}");
            assert_eq!(files_and_sizes(&directory), files);
        }
        fs::write(&current_file, current_file_bytes).unwrap();
        assert!(every_row(&open::<RocksStorage>(&directory)) == expected);
    }
}

#[test]
fn a_database_that_is_open_already_is_refused() {
    let directory = TempDir::new().unwrap();
    let _held = open::<RocksStorage>(&directory);
    let error = RocksStorage::open(database_path(&directory)).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

#[test]
fn a_file_in_place_of_the_directory_is_refused() {
    let directory = TempDir::new().unwrap();
    File::create(database_path(&directory)).unwrap();
    let error = RocksStorage::open(database_path(&directory)).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

#[test]
fn only_the_exact_format_marker_is_accepted() {
    let expected = format_marker(FORMAT_VERSION);
    let directory = TempDir::new().unwrap();
    for _ in 0..2 {
        assert_eq!(
            open::<RocksStorage>(&directory).table_rows(CHAIN_META),
            vec![(FORMAT_VERSION_KEY.as_bytes().to_vec(), expected.to_vec())]
        );
    }
    for marker in [
        format_marker(0).to_vec(),
        format_marker(2).to_vec(),
        expected[..11].to_vec(),
        [expected.as_slice(), &[0]].concat(),
    ] {
        let directory = TempDir::new().unwrap();
        let storage = open::<RocksStorage>(&directory);
        storage
            .database
            .put_cf(
                storage.table(CHAIN_META),
                FORMAT_VERSION_KEY.as_bytes(),
                &marker,
            )
            .unwrap();
        drop(storage);
        let error = RocksStorage::open(database_path(&directory)).unwrap_err();
        assert!(
            matches!(&error, OpenError::FormatVersion { found } if *found == marker),
            "{error}"
        );
    }
}

/// The database of another program, with its rows in the table RocksDB gives every database, or
/// in one that the program named.
#[test]
fn the_database_of_another_program_is_refused() {
    for table in [DEFAULT_COLUMN_FAMILY_NAME, "table_of_another_program"] {
        let directory = TempDir::new().unwrap();
        let database =
            DB::open_cf(&database_options(), database_path(&directory), [table]).unwrap();
        let handle = database.cf_handle(table).unwrap();
        database.put_cf(handle, b"key", b"row").unwrap();
        drop(database);
        let files = files_and_sizes(&directory);
        let error = RocksStorage::open(database_path(&directory)).unwrap_err();
        assert!(
            matches!(&error, OpenError::FormatVersion { found } if found.is_empty()),
            "{error}"
        );
        assert_eq!(files_and_sizes(&directory), files);
    }
}

/// The files of the database in `directory` with their sizes, without the reports of its work that
/// RocksDB writes to `LOG` files.
fn files_and_sizes(directory: &TempDir) -> Vec<(OsString, u64)> {
    let mut files: Vec<_> = fs::read_dir(database_path(directory))
        .unwrap()
        .map(|file| file.unwrap())
        .filter(|file| !file.file_name().to_string_lossy().starts_with("LOG"))
        .map(|file| (file.file_name(), file.metadata().unwrap().len()))
        .collect();
    files.sort();
    files
}

/// As on redb: a build that has one more table opens a database in its own format and creates the
/// table, and refuses one in another format, which it leaves as it is.
#[test]
fn a_database_that_lacks_a_table_is_judged_by_its_format_before_it_gets_the_table() {
    for version in [FORMAT_VERSION, FORMAT_VERSION + 1] {
        let directory = TempDir::new().unwrap();
        let tables = &TABLES[1..];
        let database = DB::open_cf(&database_options(), database_path(&directory), tables).unwrap();
        let chain_meta = database.cf_handle(CHAIN_META).unwrap();
        let marker = format_marker(version);
        database
            .put_cf(chain_meta, FORMAT_VERSION_KEY.as_bytes(), marker)
            .unwrap();
        drop(database);
        let files = files_and_sizes(&directory);
        let opened = RocksStorage::open(database_path(&directory));
        if version == FORMAT_VERSION {
            let storage = opened.unwrap();
            assert_eq!(
                storage.table_rows(CHAIN_META),
                vec![(FORMAT_VERSION_KEY.as_bytes().to_vec(), marker.to_vec())]
            );
            assert!(storage.table_rows(TABLES[0]).is_empty());
        } else {
            let error = opened.unwrap_err();
            assert!(
                matches!(&error, OpenError::FormatVersion { found } if *found == marker),
                "{error}"
            );
            assert_eq!(files_and_sizes(&directory), files);
        }
    }
}

#[test]
fn rows_without_a_format_marker_are_refused() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<RocksStorage>(&directory);
    storage.write(vec![WriteOp::PutScore {
        ip: IpAddr::from([10, 0, 0, 1]),
        score: 1,
    }]);
    storage.remove_row(CHAIN_META, FORMAT_VERSION_KEY.as_bytes());
    drop(storage);
    let error = RocksStorage::open(database_path(&directory)).unwrap_err();
    assert!(
        matches!(&error, OpenError::FormatVersion { found } if found.is_empty()),
        "{error}"
    );
}

/// The tables are created one by one: a crash can leave some of them, and no marker.
#[test]
fn a_database_whose_creation_was_cut_short_opens_as_a_new_one() {
    let directory = TempDir::new().unwrap();
    let database =
        DB::open_cf(&database_options(), database_path(&directory), &TABLES[..3]).unwrap();
    drop(database);
    let storage = open::<RocksStorage>(&directory);
    let new_storage = open::<RocksStorage>(&TempDir::new().unwrap());
    assert_eq!(every_row(&storage), every_row(&new_storage));
}
