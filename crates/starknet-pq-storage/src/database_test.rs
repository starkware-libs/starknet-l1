use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::database_path;
use crate::rocks_database::RocksDatabase;
use crate::table_names::{ACCOUNTS, CHAIN_META, FORMAT_VERSION_KEY, HEADERS, TABLES};

fn open(directory: &TempDir) -> RocksDatabase {
    RocksDatabase::open(&database_path(directory)).unwrap()
}

fn row(database: &RocksDatabase, table: &'static str, key: &[u8]) -> Option<Vec<u8>> {
    let row = database.row(table, key).unwrap();
    row.map(|row| row.to_vec())
}

fn rows(
    database: &RocksDatabase,
    table: &'static str,
    first_key: &[u8],
    end_key: Option<&[u8]>,
) -> Vec<KeyedRow> {
    let rows = database.rows(table, first_key, end_key).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn a_new_database_has_every_table_and_only_its_marker() {
    let directory = TempDir::new().unwrap();
    let database = open(&directory);
    for table in TABLES {
        let expected: &[KeyedRow] = match table {
            CHAIN_META => &[(
                FORMAT_VERSION_KEY.as_bytes().into(),
                format_marker(FORMAT_VERSION).into(),
            )],
            _ => &[],
        };
        assert_eq!(rows(&database, table, &[], None), expected, "{table}");
    }
}

#[test]
fn rows_are_read_by_key_and_by_range_in_the_order_of_their_keys() {
    let directory = TempDir::new().unwrap();
    let mut database = open(&directory);
    // Neither the order of the insertions nor that of the lengths. The last key is above every
    // other of its length, and one row is empty.
    let stored_rows: [(&[u8], &[u8]); 5] = [
        (&[2, 1], b"d"),
        (&[1], b"b"),
        (&[0xff, 0xff], b""),
        (&[0, 9, 9], b"a"),
        (&[1, 0], b"c"),
    ];
    for (key, value) in stored_rows {
        let mut changes = Changes::default();
        changes.insert(HEADERS, key, value.to_vec());
        database.commit(changes).unwrap();
    }
    let [row_d, row_b, row_e, row_a, row_c] = stored_rows;
    let expected_rows: [KeyedRow; 5] =
        [row_a, row_b, row_c, row_d, row_e].map(|(key, value)| (Box::from(key), Box::from(value)));

    for (key, value) in stored_rows {
        assert_eq!(row(&database, HEADERS, key), Some(value.to_vec()));
    }
    // Neither the start of a key nor a longer one finds its row, nor does another table.
    for absent_key in [&[2][..], &[1, 0, 0], &[]] {
        assert_eq!(row(&database, HEADERS, absent_key), None);
    }
    assert_eq!(row(&database, ACCOUNTS, &[1]), None);

    // The first key is in the range, the end is not, and neither needs to have a row.
    for (first_key, end_key, expected_range) in [
        (&[][..], None, 0..5),
        (&[1], None, 1..5),
        (&[1], Some(&[2, 1][..]), 1..3),
        (&[0, 9, 9, 0], Some(&[2]), 1..3),
        (&[0xff, 0xff], None, 4..5),
        (&[0xff, 0xff, 0], None, 5..5),
        (&[1], Some(&[1]), 1..1),
    ] {
        assert_eq!(
            rows(&database, HEADERS, first_key, end_key),
            expected_rows[expected_range],
            "from {first_key:?} to {end_key:?}"
        );
    }
}

#[test]
fn a_commit_stores_and_removes_rows_of_every_table_it_names() {
    let directory = TempDir::new().unwrap();
    let mut database = open(&directory);
    let mut first_changes = Changes::default();
    first_changes.insert(HEADERS, b"kept", b"1".to_vec());
    first_changes.insert(HEADERS, b"removed", b"2".to_vec());
    first_changes.insert(ACCOUNTS, b"replaced", b"3".to_vec());
    database.commit(first_changes).unwrap();
    let mut second_changes = Changes::default();
    second_changes.remove(HEADERS, b"removed");
    second_changes.remove(HEADERS, b"never there");
    second_changes.insert(ACCOUNTS, b"replaced", b"4".to_vec());
    second_changes.insert(ACCOUNTS, b"new", b"5".to_vec());
    database.commit(second_changes).unwrap();
    assert_eq!(
        rows(&database, HEADERS, &[], None),
        [(Box::from(&b"kept"[..]), Box::from(&b"1"[..]))]
    );
    assert_eq!(
        rows(&database, ACCOUNTS, &[], None),
        [
            (Box::from(&b"new"[..]), Box::from(&b"5"[..])),
            (Box::from(&b"replaced"[..]), Box::from(&b"4"[..])),
        ]
    );
}

#[test]
fn commits_are_there_in_order_after_a_reopen() {
    let directory = TempDir::new().unwrap();
    let mut database = open(&directory);
    for value in [b"1", b"2", b"3"] {
        let mut changes = Changes::default();
        changes.insert(HEADERS, b"key", value.to_vec());
        database.commit(changes).unwrap();
        assert_eq!(row(&database, HEADERS, b"key"), Some(value.to_vec()));
    }
    drop(database);
    assert_eq!(row(&open(&directory), HEADERS, b"key"), Some(b"3".to_vec()));
}
