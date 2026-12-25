use redb::{DatabaseError, StorageError, TableHandle};
use starknet_pq_p2p::hash::BlockHash;
use starknet_pq_p2p::storage::{MemoryStorage, Storage, WriteOp};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::units::Height;
use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test::{
    assert_same_contents, floors, leftover_from, next_block_ops, no_rows, pieces_of,
    prunable_reads, prune_whole_block, stored_chain, writes,
};
use crate::disk_storage::disk_storage_test_support::{TableRows, open};

/// A copy of the file of a database still open is the file a killed process leaves: nothing
/// that a close writes is in it.
#[test]
fn a_file_left_by_a_killed_process_opens_without_a_full_repair() {
    let last_synced = writes()
        .iter()
        .rposition(|ops| ops.iter().any(WriteOp::must_survive_a_crash))
        .unwrap();
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<RedbDatabase>(&directory);
    let mut in_memory = MemoryStorage::new();
    for (index, ops) in writes().into_iter().enumerate() {
        on_disk.write(ops.clone());
        // The killed process loses what it wrote after its last synced write.
        if index <= last_synced {
            in_memory.write(ops);
        }
    }

    let killed_copy = TempDir::new().unwrap();
    std::fs::copy(
        directory.path().join("chain.redb"),
        killed_copy.path().join("chain.redb"),
    )
    .unwrap();
    let open_result = redb::Database::builder()
        .set_repair_callback(|repair| repair.abort())
        .create(killed_copy.path().join("chain.redb"));
    assert!(open_result.is_ok(), "{:?}", open_result.err());
    drop(open_result);

    assert_same_contents(&open::<RedbDatabase>(&killed_copy), &in_memory);
}

#[test]
fn a_file_another_process_holds_open_is_refused() {
    let directory = TempDir::new().unwrap();
    let _held = open::<RedbDatabase>(&directory);
    let error = RedbDatabase::open(&directory.path().join("chain.redb")).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

#[test]
fn test_a_database_without_a_marker_is_refused_without_changing_its_rows() {
    let directory = file_with_meta_row("unrelated", &15_u64.to_be_bytes());
    let path = directory.path().join("chain.redb");
    let before = tables_and_meta_rows(&path);
    let error = RedbDatabase::open(&path).unwrap_err();
    assert!(
        matches!(&error, OpenError::FormatVersion { found } if found.is_empty()),
        "{error}"
    );
    assert_eq!(tables_and_meta_rows(&path), before);
}

#[test]
fn test_only_the_exact_storage_marker_is_accepted() {
    assert_eq!(FORMAT_VERSION, 1);
    let expected = b"SNPQ\x00\x00\x00\x00\x00\x00\x00\x01";
    for marker in [
        format_marker(0).to_vec(),
        format_marker(2).to_vec(),
        FORMAT_VERSION.to_be_bytes().to_vec(),
        expected[..11].to_vec(),
        [expected.as_slice(), &[0]].concat(),
    ] {
        let directory = file_with_meta_row(FORMAT_VERSION_KEY, &marker);
        let path = directory.path().join("chain.redb");
        let before = tables_and_meta_rows(&path);
        let error = RedbDatabase::open(&path).unwrap_err();
        assert!(
            matches!(&error, OpenError::FormatVersion { found } if found == &marker),
            "{error}"
        );
        assert_eq!(tables_and_meta_rows(&path), before);
    }
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("chain.redb");
    for _ in 0..2 {
        drop(RedbDatabase::open(&path).unwrap());
        assert_eq!(
            tables_and_meta_rows(&path).1,
            vec![(FORMAT_VERSION_KEY.as_bytes().to_vec(), expected.to_vec())]
        );
    }
}

#[test]
fn a_file_that_is_not_a_database_is_refused() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("chain.redb");
    std::fs::write(
        &path,
        b"not a database, but long enough to be read as a header",
    )
    .unwrap();
    let error = RedbDatabase::open(&path).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

/// A damaged file that redb 4.5.0 opened as an empty database, which this storage then took for a
/// new one: the newest commit's pages are lost, and the header's record of the commit before it is
/// torn so that it names no tables. While the header says that the newest commit was made in two
/// phases, as every synced commit of this storage is, redb never turns to that record. No checksum
/// covers the bit that says so, and it is lost here too.
#[test]
fn a_damaged_file_is_refused_at_every_open_and_not_taken_for_a_new_one() {
    // The header of a redb file: a byte of flags, and two commit slots, each of which starts with
    // the version of the file format.
    const PAGE_BYTES: usize = 4096;
    const FLAGS_OFFSET: usize = 9;
    const NEWEST_SLOT_FLAG: u8 = 1;
    const TWO_PHASE_COMMIT_FLAG: u8 = 4;
    const SLOT_OFFSETS: [usize; 2] = [64, 192];
    const SLOT_BYTES: usize = 128;

    let directory = TempDir::new().unwrap();
    let mut storage = open::<RedbDatabase>(&directory);
    storage.bind_to_network(b"network 1").unwrap();
    drop(storage);

    let path = directory.path().join("chain.redb");
    let mut file_bytes = std::fs::read(&path).unwrap();
    let flags = file_bytes[FLAGS_OFFSET];
    assert_eq!(flags & TWO_PHASE_COMMIT_FLAG, TWO_PHASE_COMMIT_FLAG);
    file_bytes[FLAGS_OFFSET] = flags & !TWO_PHASE_COMMIT_FLAG;
    let older_slot = SLOT_OFFSETS[usize::from(flags & NEWEST_SLOT_FLAG == 0)];
    file_bytes[older_slot + 1..older_slot + SLOT_BYTES].fill(0);
    file_bytes[PAGE_BYTES..].fill(0);
    std::fs::write(&path, &file_bytes).unwrap();

    for _ in 0..2 {
        let error = RedbDatabase::open(&path).unwrap_err();
        assert!(
            matches!(
                error,
                OpenError::Database(DatabaseError::Storage(StorageError::Corrupted(_)))
            ),
            "{error}"
        );
        assert!(std::fs::read(&path).unwrap() == file_bytes);
    }
}

/// A directory holding `chain.redb`, a file whose one row is the `chain_meta` row `key` with
/// the given marker.
fn file_with_meta_row(key: &str, marker: &[u8]) -> TempDir {
    let directory = TempDir::new().unwrap();
    let database = redb::Database::create(directory.path().join("chain.redb")).unwrap();
    let transaction = database.begin_write().unwrap();
    transaction
        .open_table(definition(CHAIN_META))
        .unwrap()
        .insert(key.as_bytes(), marker)
        .unwrap();
    transaction.commit().unwrap();
    directory
}

/// The names of the tables of the file at `path`, sorted, and its `chain_meta` rows, by key.
fn tables_and_meta_rows(path: &Path) -> (Vec<String>, TableRows) {
    let database = redb::Database::create(path).unwrap();
    let read = database.begin_read().unwrap();
    let mut table_names: Vec<String> = read
        .list_tables()
        .unwrap()
        .map(|table| table.name().to_string())
        .collect();
    table_names.sort();
    let meta_rows = read
        .open_table(definition(CHAIN_META))
        .unwrap()
        .iter()
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.value().to_vec(), value.value().to_vec())
        })
        .collect();
    (table_names, meta_rows)
}

/// A copy of the file of the database `directory` holds open: the file a killed process
/// leaves.
fn killed_copy(directory: &TempDir) -> TempDir {
    let database_name = RedbDatabase::ENGINE.database_name();
    let copy = TempDir::new().unwrap();
    std::fs::copy(
        directory.path().join(database_name),
        copy.path().join(database_name),
    )
    .unwrap();
    copy
}

#[test]
fn a_pruning_write_is_synced_only_with_a_block_it_is_written_with() {
    let (_directory, _on_disk, blocks) = stored_chain::<RedbDatabase>(1, 1);
    let prune_ops = [
        prune_whole_block(&blocks[1]),
        vec![
            WriteOp::SetPruneFloors {
                floors: floors(2, 2),
            },
            WriteOp::SetPruneLeftover {
                leftover: Some(leftover_from(&blocks[1], 0)),
            },
            WriteOp::SetPruneLeftover { leftover: None },
        ],
    ]
    .concat();
    assert!(!prune_ops.iter().any(WriteOp::must_survive_a_crash));
    let (_, connect_ops) = next_block_ops(blocks.last(), 1);
    assert!(
        [connect_ops, prune_ops]
            .concat()
            .iter()
            .any(WriteOp::must_survive_a_crash)
    );
}

/// A pruning write alone is not synced, so a kill before the next synced write loses it, and
/// loses it whole: no row of it is in the file. One written with a block that connects is
/// synced with the block, and so is every write before it.
#[test]
fn a_kill_loses_a_pruning_write_whole_and_keeps_one_written_with_a_connected_block() {
    let (directory, mut on_disk, mut blocks) = stored_chain::<RedbDatabase>(2, 2);
    let entries: Vec<TxListEntry> = blocks
        .iter()
        .flat_map(|chain_block| chain_block.entries.clone())
        .collect();
    let block_hashes: Vec<BlockHash> = blocks
        .iter()
        .map(|chain_block| chain_block.block_hash)
        .collect();
    let unpruned = prunable_reads(&on_disk, &entries, &block_hashes);

    // The first block goes but for its second transaction, which is left for a later write.
    let [first_piece, second_piece] = pieces_of(&blocks[1]);
    on_disk.write(first_piece);
    let pruned = prunable_reads(&on_disk, &entries, &block_hashes);
    assert_eq!(pruned.prune_floors, floors(2, 2));
    assert_eq!(pruned.prune_leftover, Some(leftover_from(&blocks[1], 1)));
    assert_eq!(pruned.block_undos[1], None);
    let killed = killed_copy(&directory);
    assert_eq!(
        prunable_reads(&open::<RedbDatabase>(&killed), &entries, &block_hashes),
        unpruned
    );

    // The next block connects, which is synced, and with it the piece before: a kill now
    // leaves the leftover with exactly the rows it names.
    let (third, ops) = next_block_ops(blocks.last(), 2);
    on_disk.write(ops);
    blocks.push(third);
    let killed = killed_copy(&directory);
    let half = prunable_reads(&open::<RedbDatabase>(&killed), &entries, &block_hashes);
    assert_eq!(half, prunable_reads(&on_disk, &entries, &block_hashes));
    assert_eq!(half.prune_leftover, Some(leftover_from(&blocks[1], 1)));
    // The transactions of genesis, then those of the first block.
    assert_eq!(
        half.txs[2..4].iter().map(|tx| tx.held).collect::<Vec<_>>(),
        vec![false, true]
    );

    // The next block connects in one write with the rest of the first and the pruning of
    // the second.
    let (fourth, mut ops) = next_block_ops(blocks.last(), 2);
    ops.extend(second_piece);
    ops.extend(prune_whole_block(&blocks[2]));
    ops.push(WriteOp::SetPruneFloors {
        floors: floors(3, 3),
    });
    on_disk.write(ops);
    blocks.push(fourth);
    let expected = prunable_reads(&on_disk, &entries, &block_hashes);
    assert_eq!(expected.prune_floors, floors(3, 3));
    assert_eq!(expected.prune_leftover, None);
    assert_eq!(expected.head.unwrap().height, Height(4));
    assert_eq!(expected.block_tx_lists[1..3], [None, None]);
    assert_eq!(
        expected.txs[2..6],
        entries[2..6].iter().map(no_rows).collect::<Vec<_>>()
    );
    let killed = killed_copy(&directory);
    assert_eq!(
        prunable_reads(&open::<RedbDatabase>(&killed), &entries, &block_hashes),
        expected
    );
}
