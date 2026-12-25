use std::panic::{AssertUnwindSafe, catch_unwind};

use proptest::prelude::*;
use starknet_pq_p2p::storage::{BlockStatus, BlockTx, MemoryStorage, WriteOp};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::{
    TestStorage, every_row, on_every_engine, open,
};
use crate::redb_storage::RedbStorage;
use crate::redb_storage::redb_storage_test::{
    NUM_PROPERTY_CASES, block, contents, copy_of, generated_prune_op, listed_entry,
    proven_chain_writes, proven_contents, prunable_reads, prunable_store, signed_tx, store_block,
    transaction, writes,
};
use crate::rocks_storage::RocksStorage;

on_every_engine! {
    a_write_that_panics_midway_changes_nothing,
}

/// The memory storage and one storage of each engine, which take the same writes.
struct EveryStorage {
    in_memory: MemoryStorage,
    redb: RedbStorage,
    rocks: RocksStorage,
}

impl EveryStorage {
    /// The storages in `directory`, with the memory storage that took the same writes so far.
    fn open(directory: &TempDir, in_memory: MemoryStorage) -> Self {
        Self {
            in_memory,
            redb: open(directory),
            rocks: open(directory),
        }
    }

    /// Gives `ops` to the memory storage one at a time, so that each sees those before it, and
    /// to the storages on disk as one write. An op that names an entry no storage holds is left
    /// out: every storage refuses it.
    fn write(&mut self, ops: Vec<WriteOp>) {
        let mut accepted_ops = Vec::new();
        for op in ops {
            let names_no_missing_entry = match &op {
                WriteOp::MarkProven { entry, .. } => self.in_memory.has_entry(entry),
                WriteOp::PutBlock { transactions, .. } => transactions.iter().all(|tx| match tx {
                    BlockTx::Stored(entry) => self.in_memory.has_entry(entry),
                    BlockTx::Signed { .. } | BlockTx::Proven { .. } => true,
                }),
                _ => true,
            };
            if names_no_missing_entry {
                self.in_memory.write(vec![op.clone()]);
                accepted_ops.push(op);
            }
        }
        self.redb.write(accepted_ops.clone());
        self.rocks.write(accepted_ops);
    }

    /// Checks that every storage reads the same, and that the engines hold the same rows.
    fn assert_same(&self) {
        let expected = (contents(&self.in_memory), proven_contents(&self.in_memory));
        assert_eq!(
            (contents(&self.redb), proven_contents(&self.redb)),
            expected
        );
        assert_eq!(
            (contents(&self.rocks), proven_contents(&self.rocks)),
            expected
        );
        assert_eq!(every_row(&self.rocks), every_row(&self.redb));
    }

    /// Checks that every storage reads the same of `entries` and of the blocks `block_hashes`,
    /// what a pruning pass deletes and what it must leave, and that the engines hold the same
    /// rows.
    fn assert_same_prunable(&self, entries: &[TxListEntry], block_hashes: &[BlockHash]) {
        let expected = prunable_reads(&self.in_memory, entries, block_hashes);
        assert_eq!(prunable_reads(&self.redb, entries, block_hashes), expected);
        assert_eq!(prunable_reads(&self.rocks, entries, block_hashes), expected);
        assert_eq!(every_row(&self.rocks), every_row(&self.redb));
    }
}

/// Ops on the one entry of a payment of `sender` at `nonce`, by name: the ops that read a row
/// before they change it, in each form that can meet another. Each block is this payment's own.
fn ops_on_one_entry(sender: u8, nonce: u64) -> Vec<(&'static str, WriteOp)> {
    let payment = transaction(sender, nonce);
    let entry = listed_entry(&payment);
    let tx_hash = entry.tx_hash;
    let parent_hash = BlockHash::from(*tx_hash.as_bytes());
    // The same key signed both copies, so they share the entry.
    let [first_copy, second_copy] = [1, 2].map(|signature| copy_of(&payment, sender, signature));
    let proven = |after| BlockTx::Proven {
        entry: entry.clone(),
        body: payment.body.clone(),
        after: BlockHash::from([after; 32]),
    };
    let put_tx = |transaction| WriteOp::PutTx {
        tx_hash,
        transaction,
    };
    let mark_proven = |after| WriteOp::MarkProven {
        entry: entry.clone(),
        after: BlockHash::from([after; 32]),
    };
    let put_block = |salt, transactions| store_block(block(parent_hash, 1, salt).1, transactions);
    vec![
        ("put", put_tx(first_copy.clone())),
        ("put another copy", put_tx(second_copy.clone())),
        ("mark", mark_proven(1)),
        ("mark for another range", mark_proven(2)),
        ("block", put_block(1, vec![signed_tx(first_copy.clone())])),
        (
            "block with another copy",
            put_block(2, vec![signed_tx(second_copy)]),
        ),
        ("block with a mark", put_block(3, vec![proven(3)])),
        (
            "block with the stored entry",
            put_block(4, vec![BlockTx::Stored(entry.clone())]),
        ),
        (
            "block with a copy then a mark",
            put_block(5, vec![signed_tx(first_copy.clone()), proven(4)]),
        ),
        (
            "block with a mark then a copy",
            put_block(6, vec![proven(5), signed_tx(first_copy)]),
        ),
        (
            "status of the first block",
            WriteOp::SetBlockStatus {
                block_hash: block(parent_hash, 1, 1).0,
                status: BlockStatus::StateInvalid,
            },
        ),
    ]
}

/// Two ops in one write act as the same two in two writes, whatever each finds: every pair of
/// ops that read what they change, on an entry that is absent, signed or proven before.
#[test]
fn an_op_sees_what_the_op_before_it_in_the_same_write_changed() {
    let directory = TempDir::new().unwrap();
    let mut storages = EveryStorage::open(&directory, MemoryStorage::new());
    let num_ops = ops_on_one_entry(1, 0).len();
    let mut nonce = 0;
    for first in 0..num_ops {
        for second in 0..num_ops {
            for start in ["absent", "signed", "proven"] {
                // A payment, and so an entry, of the case's own.
                nonce += 1;
                let payment = transaction(1, nonce);
                let entry = listed_entry(&payment);
                let signed = WriteOp::PutTx {
                    tx_hash: entry.tx_hash,
                    transaction: copy_of(&payment, 1, 3),
                };
                let mark = WriteOp::MarkProven {
                    entry: entry.clone(),
                    after: BlockHash::from([9; 32]),
                };
                match start {
                    "absent" => {}
                    "signed" => storages.write(vec![signed]),
                    _ => storages.write(vec![signed, mark]),
                }
                let ops = ops_on_one_entry(1, nonce);
                let [(first_name, first_op), (second_name, second_op)] =
                    [first, second].map(|index| ops[index].clone());
                storages.write(vec![first_op, second_op]);

                let case = format!("{first_name}, then {second_name}, on an entry {start} before");
                let EveryStorage {
                    in_memory,
                    redb,
                    rocks,
                } = &storages;
                let expected = (in_memory.listed_tx(&entry), in_memory.proven_by(&entry));
                assert_eq!(
                    (redb.listed_tx(&entry), redb.proven_by(&entry)),
                    expected,
                    "redb: {case}"
                );
                assert_eq!(
                    (rocks.listed_tx(&entry), rocks.proven_by(&entry)),
                    expected,
                    "RocksDB: {case}"
                );
            }
        }
    }
    storages.assert_same();
}

/// Differential: writes of any ops, in any order and grouped in any way, leave the same rows
/// in every engine's database, which reads as the memory storage does, also once reopened.
#[test]
fn any_writes_leave_every_storage_the_same() {
    // The scripts use every op, on few enough rows that ops drawn from them often meet.
    let mut ops: Vec<WriteOp> = writes()
        .into_iter()
        .chain(proven_chain_writes())
        .flatten()
        .collect();
    ops.extend(
        [1, 2, 3]
            .into_iter()
            .flat_map(|sender| ops_on_one_entry(sender, 0))
            .map(|(_, op)| op),
    );
    let ops_of_a_write = proptest::collection::vec(proptest::sample::select(ops), 1..16);
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        generated_writes in proptest::collection::vec(ops_of_a_write, 1..8),
    )| {
        let directory = TempDir::new().unwrap();
        let mut storages = EveryStorage::open(&directory, MemoryStorage::new());
        for ops in generated_writes {
            storages.write(ops);
            storages.assert_same();
        }
        let EveryStorage { in_memory, redb, rocks } = storages;
        drop((redb, rocks));
        EveryStorage::open(&directory, in_memory).assert_same();
    });
}

/// Differential: any pruning ops over a few stored blocks and transactions, the rows of a block
/// or not, there or not, leave the same rows in every engine's database, which reads as the
/// memory storage does, also once reopened.
#[test]
fn any_pruning_ops_leave_every_storage_the_same() {
    let (block_hashes, entries, stored_ops) = prunable_store();
    let ops_of_a_write = proptest::collection::vec(generated_prune_op(), 1..4);
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        generated_writes in proptest::collection::vec(ops_of_a_write, 1..6),
    )| {
        let directory = TempDir::new().unwrap();
        let mut storages = EveryStorage::open(&directory, MemoryStorage::new());
        storages.write(stored_ops.clone());
        // Every entry of the store is held but the last, which no block lists.
        let held: Vec<bool> = entries
            .iter()
            .map(|entry| storages.in_memory.has_entry(entry))
            .collect();
        prop_assert_eq!(held, vec![true, true, true, true, true, false]);
        storages.assert_same_prunable(&entries, &block_hashes);
        for ops in generated_writes {
            storages.write(ops);
            storages.assert_same_prunable(&entries, &block_hashes);
        }
        let EveryStorage { in_memory, redb, rocks } = storages;
        drop((redb, rocks));
        EveryStorage::open(&directory, in_memory).assert_same_prunable(&entries, &block_hashes);
    });
}

fn a_write_that_panics_midway_changes_nothing<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    let mut script = writes().into_iter().chain(proven_chain_writes());
    on_disk.write(script.next().unwrap());
    let rows_before = every_row(&on_disk);

    // Changes in every table, then an op that the storage refuses.
    let ops: Vec<WriteOp> = script.flatten().collect();
    let never_stored = listed_entry(&transaction(4, 0));
    let refused_op = WriteOp::MarkProven {
        entry: never_stored,
        after: BlockHash::default(),
    };
    let refused_ops = [ops.clone(), vec![refused_op]].concat();
    catch_unwind(AssertUnwindSafe(|| on_disk.write(refused_ops))).unwrap_err();
    drop(on_disk);
    let mut on_disk = open::<S>(&directory);
    assert_eq!(every_row(&on_disk), rows_before);

    // The same ops are one write without it.
    on_disk.write(ops);
    let mut in_memory = MemoryStorage::new();
    for ops in writes().into_iter().chain(proven_chain_writes()) {
        in_memory.write(ops);
    }
    assert_eq!(contents(&on_disk), contents(&in_memory));
    assert_eq!(proven_contents(&on_disk), proven_contents(&in_memory));
}
