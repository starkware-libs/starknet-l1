use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::on_every_engine;
use crate::table_names::{ACCOUNTS, CHAIN_META, FORMAT_VERSION_KEY, HEADERS, TABLES};

// What the storage relies on, of each engine alone.
on_every_engine! {
    a_new_database_has_every_table_and_only_its_marker,
    rows_are_read_by_key_and_by_range_in_the_order_of_their_keys,
    a_commit_stores_and_removes_rows_of_every_table_it_names,
    commits_of_both_kinds_are_there_in_order_after_a_reopen,
}

fn open<D: Database>(directory: &TempDir) -> D {
    D::open(&directory.path().join("database")).unwrap()
}

fn row<D: Database>(database: &D, table: &'static str, key: &[u8]) -> Option<Vec<u8>> {
    let row = database.row(table, key).unwrap();
    row.map(|row| row.to_vec())
}

fn rows<D: Database>(
    database: &D,
    table: &'static str,
    first_key: &[u8],
    end_key: Option<&[u8]>,
) -> Vec<KeyedRow> {
    let rows = database.rows(table, first_key, end_key).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn a_new_database_has_every_table_and_only_its_marker<D: Database>() {
    let directory = TempDir::new().unwrap();
    let database = open::<D>(&directory);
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

fn rows_are_read_by_key_and_by_range_in_the_order_of_their_keys<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut database = open::<D>(&directory);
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
        database.commit(changes, true).unwrap();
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

    assert_eq!(
        database.keys(HEADERS, |key| Box::from(key)).unwrap(),
        expected_rows.each_ref().map(|(key, _)| key.clone())
    );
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

fn a_commit_stores_and_removes_rows_of_every_table_it_names<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut database = open::<D>(&directory);
    let mut first_changes = Changes::default();
    first_changes.insert(HEADERS, b"kept", b"1".to_vec());
    first_changes.insert(HEADERS, b"removed", b"2".to_vec());
    first_changes.insert(ACCOUNTS, b"replaced", b"3".to_vec());
    database.commit(first_changes, true).unwrap();
    let mut second_changes = Changes::default();
    second_changes.remove(HEADERS, b"removed");
    second_changes.remove(HEADERS, b"never there");
    second_changes.insert(ACCOUNTS, b"replaced", b"4".to_vec());
    second_changes.insert(ACCOUNTS, b"new", b"5".to_vec());
    database.commit(second_changes, true).unwrap();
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

/// A close is no crash, so it loses no commit, whatever that was asked to survive.
fn commits_of_both_kinds_are_there_in_order_after_a_reopen<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut database = open::<D>(&directory);
    for (value, must_survive_a_crash) in [(b"1", false), (b"2", true), (b"3", false)] {
        let mut changes = Changes::default();
        changes.insert(HEADERS, b"key", value.to_vec());
        database.commit(changes, must_survive_a_crash).unwrap();
        assert_eq!(row(&database, HEADERS, b"key"), Some(value.to_vec()));
    }
    drop(database);
    assert_eq!(
        row(&open::<D>(&directory), HEADERS, b"key"),
        Some(b"3".to_vec())
    );
}
