use std::collections::BTreeMap;

use proptest::prelude::*;
use starknet_pq_ledger_core::{Amount, CancelCount, Transfer, Transfers};

use crate::delayed_queue_in_block::{DelayedQueueError, DelayedQueueInBlock};
use crate::hash::{Address, Digest, TxHash};
use crate::storage::{
    DelayedTransfer, DelayedTransferKey, MemoryStorage, StateRow, StateStorage, Storage, WriteOp,
};

const fn key(release_time: u64, sequence_number: u64) -> DelayedTransferKey {
    DelayedTransferKey {
        release_time,
        sequence_number,
    }
}

/// The least key: a read from it gives the head of the queue.
const LEAST_KEY: DelayedTransferKey = key(0, 0);

/// A transfer of 500 that the account of `sender_byte` requested, which waits.
fn transfer(sender_byte: u8) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash(Digest([sender_byte; 32])),
        Address(Digest([sender_byte; 32])),
        1_000,
        CancelCount(0),
        1,
        Transfers::new(vec![Transfer {
            recipient: Address(Digest([0xee; 32])),
            amount: Amount(500),
        }])
        .expect("one transfer is a list of transfers"),
    )
    .expect("one record for one transfer")
}

/// A head whose queue holds `rows` and whose counter is at `next_sequence_number`.
fn head_with(
    rows: &[(DelayedTransferKey, DelayedTransfer)],
    next_sequence_number: u64,
) -> MemoryStorage {
    let mut storage = MemoryStorage::new();
    storage.write(
        rows.iter()
            .map(|(key, delayed_transfer)| {
                WriteOp::PutStateRow(StateRow::DelayedTransfer(
                    *key,
                    Some(delayed_transfer.clone()),
                ))
            })
            .chain([WriteOp::PutStateRow(StateRow::DelayedSequence(
                next_sequence_number,
            ))])
            .collect(),
    );
    storage
}

/// Every row of the queue as the block sees it, from its head: each read starts at the
/// successor of the key read before.
fn rows_in_order(
    queue: &DelayedQueueInBlock,
    storage: &MemoryStorage,
) -> Vec<(DelayedTransferKey, DelayedTransfer)> {
    let mut rows = Vec::new();
    let mut from = Some(LEAST_KEY);
    while let Some(key) = from {
        let Some((found_key, delayed_transfer)) = queue.first_at_or_after(key, storage) else {
            break;
        };
        assert!(found_key >= key, "{found_key:?} is below {key:?}");
        rows.push((found_key, delayed_transfer));
        from = found_key.successor();
    }
    rows
}

/// What the block wrote, each row as it is now and as it was at the head, in key order.
fn written_in_key_order(queue: DelayedQueueInBlock) -> Vec<(StateRow, StateRow)> {
    let mut written: Vec<(StateRow, StateRow)> = queue.into_written().collect();
    written.sort_by_key(|(row, _)| row.key());
    written
}

#[test]
fn test_a_queue_in_a_block_that_wrote_nothing_reads_as_the_head_s_and_has_written_nothing() {
    let rows = [
        (key(120, 1), transfer(1)),
        (key(120, 2), transfer(2)),
        (key(180, 0), transfer(3)),
    ];
    let storage = head_with(&rows, 3);
    let queue = DelayedQueueInBlock::new();
    assert_eq!(rows_in_order(&queue, &storage), rows);
    // A key that holds a row gives that row, a key between two rows gives the next, and a
    // key above the last gives none.
    assert_eq!(
        queue.first_at_or_after(key(120, 2), &storage),
        Some(rows[1].clone())
    );
    assert_eq!(
        queue.first_at_or_after(key(120, 3), &storage),
        Some(rows[2].clone())
    );
    assert_eq!(queue.first_at_or_after(key(180, 1), &storage), None);
    assert_eq!(written_in_key_order(queue), vec![]);

    let empty_head = MemoryStorage::new();
    let queue = DelayedQueueInBlock::new();
    assert_eq!(queue.first_at_or_after(LEAST_KEY, &empty_head), None);
}

#[test]
fn test_a_row_put_in_takes_the_next_sequence_number_and_reads_in_key_order_among_the_head_s() {
    let storage = head_with(&[(key(120, 0), transfer(1)), (key(180, 1), transfer(2))], 2);
    let mut queue = DelayedQueueInBlock::new();
    // Between the head's rows, before them, and after one of the same release time.
    assert_eq!(queue.push(150, transfer(3), &storage), Ok(key(150, 2)));
    assert_eq!(queue.push(100, transfer(4), &storage), Ok(key(100, 3)));
    assert_eq!(queue.push(180, transfer(5), &storage), Ok(key(180, 4)));
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![
            (key(100, 3), transfer(4)),
            (key(120, 0), transfer(1)),
            (key(150, 2), transfer(3)),
            (key(180, 1), transfer(2)),
            (key(180, 4), transfer(5)),
        ]
    );
    // The head is as it was: nothing reaches the storage from the block.
    assert_eq!(storage.next_delayed_sequence_number(), 2);
    assert_eq!(
        storage.first_delayed_transfer(LEAST_KEY),
        Some((key(120, 0), transfer(1)))
    );
    // The block wrote its three rows, which the head did not hold, and moved the counter.
    assert_eq!(
        written_in_key_order(queue),
        vec![
            (
                StateRow::DelayedTransfer(key(100, 3), Some(transfer(4))),
                StateRow::DelayedTransfer(key(100, 3), None),
            ),
            (
                StateRow::DelayedTransfer(key(150, 2), Some(transfer(3))),
                StateRow::DelayedTransfer(key(150, 2), None),
            ),
            (
                StateRow::DelayedTransfer(key(180, 4), Some(transfer(5))),
                StateRow::DelayedTransfer(key(180, 4), None),
            ),
            (StateRow::DelayedSequence(5), StateRow::DelayedSequence(2)),
        ]
    );
}

#[test]
fn test_a_deleted_row_is_stepped_past_whether_the_head_held_it_or_the_block_put_it_in() {
    let storage = head_with(
        &[
            (key(120, 0), transfer(1)),
            (key(120, 1), transfer(2)),
            (key(180, 2), transfer(3)),
        ],
        3,
    );
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(queue.push(150, transfer(4), &storage), Ok(key(150, 3)));
    // The front of the queue, which the head holds, then the row the block put in.
    assert_eq!(queue.delete(key(120, 0), &storage), Ok(()));
    assert_eq!(
        queue.first_at_or_after(LEAST_KEY, &storage),
        Some((key(120, 1), transfer(2)))
    );
    assert_eq!(queue.delete(key(150, 3), &storage), Ok(()));
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, 1), transfer(2)), (key(180, 2), transfer(3))]
    );
    // A read from a deleted key gives the row after it.
    assert_eq!(
        queue.first_at_or_after(key(150, 3), &storage),
        Some((key(180, 2), transfer(3)))
    );
    // With every row deleted, the queue is empty from any key.
    assert_eq!(queue.delete(key(120, 1), &storage), Ok(()));
    assert_eq!(queue.delete(key(180, 2), &storage), Ok(()));
    assert_eq!(queue.first_at_or_after(LEAST_KEY, &storage), None);
    assert_eq!(rows_in_order(&queue, &storage), vec![]);
    // A row the head held is absent now and was there at the head; the one the block put in
    // and deleted is absent on both sides. A sequence number that was taken stays taken.
    assert_eq!(
        written_in_key_order(queue),
        vec![
            (
                StateRow::DelayedTransfer(key(120, 0), None),
                StateRow::DelayedTransfer(key(120, 0), Some(transfer(1))),
            ),
            (
                StateRow::DelayedTransfer(key(120, 1), None),
                StateRow::DelayedTransfer(key(120, 1), Some(transfer(2))),
            ),
            (
                StateRow::DelayedTransfer(key(150, 3), None),
                StateRow::DelayedTransfer(key(150, 3), None),
            ),
            (
                StateRow::DelayedTransfer(key(180, 2), None),
                StateRow::DelayedTransfer(key(180, 2), Some(transfer(3))),
            ),
            (StateRow::DelayedSequence(4), StateRow::DelayedSequence(3)),
        ]
    );
}

#[test]
fn test_a_rollback_takes_back_the_rows_put_in_and_deleted_and_the_sequence_numbers_taken() {
    let storage = head_with(&[(key(120, 0), transfer(1))], 1);
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(queue.push(150, transfer(2), &storage), Ok(key(150, 1)));
    queue.checkpoint();
    // A transaction that fails after it put a row in, deleted the head's row and deleted the
    // row from before the checkpoint.
    assert_eq!(queue.push(100, transfer(3), &storage), Ok(key(100, 2)));
    assert_eq!(queue.delete(key(120, 0), &storage), Ok(()));
    assert_eq!(queue.delete(key(150, 1), &storage), Ok(()));
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(100, 2), transfer(3))]
    );
    queue.rollback();
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, 0), transfer(1)), (key(150, 1), transfer(2))]
    );
    // The key whose row was rolled back reads as the head's queue has it: with no row.
    assert_eq!(
        queue.first_at_or_after(key(100, 2), &storage),
        Some((key(120, 0), transfer(1)))
    );
    // The sequence number the failed transaction took is the next one again.
    assert_eq!(queue.push(100, transfer(4), &storage), Ok(key(100, 2)));
    assert_eq!(
        written_in_key_order(queue),
        vec![
            (
                StateRow::DelayedTransfer(key(100, 2), Some(transfer(4))),
                StateRow::DelayedTransfer(key(100, 2), None),
            ),
            (
                StateRow::DelayedTransfer(key(150, 1), Some(transfer(2))),
                StateRow::DelayedTransfer(key(150, 1), None),
            ),
            (StateRow::DelayedSequence(3), StateRow::DelayedSequence(1)),
        ]
    );
}

#[test]
fn test_a_rollback_with_no_checkpoint_takes_back_every_write_of_the_queue() {
    let storage = head_with(&[(key(120, 0), transfer(1))], 1);
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(queue.push(150, transfer(2), &storage), Ok(key(150, 1)));
    assert_eq!(queue.delete(key(120, 0), &storage), Ok(()));
    queue.rollback();
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, 0), transfer(1))]
    );
    assert_eq!(written_in_key_order(queue), vec![]);
}

#[test]
fn test_the_last_sequence_number_is_taken_and_a_row_after_it_is_refused() {
    // The counter is the number after the last one given out, so the last a row takes is
    // one below the greatest `u64`.
    let storage = head_with(&[], u64::MAX - 1);
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(
        queue.push(120, transfer(1), &storage),
        Ok(key(120, u64::MAX - 1))
    );
    assert_eq!(
        queue.push(120, transfer(2), &storage),
        Err(DelayedQueueError::SequenceNumbersExhausted)
    );
    // The refused row wrote nothing: the queue holds the first alone, and the counter is
    // where the first left it.
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, u64::MAX - 1), transfer(1))]
    );
    assert_eq!(
        written_in_key_order(queue),
        vec![
            (
                StateRow::DelayedTransfer(key(120, u64::MAX - 1), Some(transfer(1))),
                StateRow::DelayedTransfer(key(120, u64::MAX - 1), None),
            ),
            (
                StateRow::DelayedSequence(u64::MAX),
                StateRow::DelayedSequence(u64::MAX - 1),
            ),
        ]
    );

    // At a head whose counter is already at the end, the first row is refused.
    let exhausted_head = head_with(&[], u64::MAX);
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(
        queue.push(120, transfer(1), &exhausted_head),
        Err(DelayedQueueError::SequenceNumbersExhausted)
    );
    assert_eq!(written_in_key_order(queue), vec![]);
}

#[test]
fn test_a_row_under_the_key_a_new_row_would_take_is_refused_and_nothing_is_written() {
    // A state seeded to break the invariant: the counter is at a sequence number that a row
    // of the queue has.
    let storage = head_with(&[(key(120, 5), transfer(1))], 5);
    let mut queue = DelayedQueueInBlock::new();
    assert_eq!(
        queue.push(120, transfer(2), &storage),
        Err(DelayedQueueError::KeyInUse(key(120, 5)))
    );
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, 5), transfer(1))]
    );
    assert_eq!(written_in_key_order(queue), vec![]);
}

#[test]
fn test_deleting_a_row_the_queue_does_not_hold_is_refused_and_nothing_is_written() {
    let storage = head_with(&[(key(120, 0), transfer(1))], 1);
    let mut queue = DelayedQueueInBlock::new();
    // A key beside the one that holds a row, and a key of an empty part of the queue.
    for absent_key in [key(120, 1), key(119, 0), key(u64::MAX, u64::MAX)] {
        assert_eq!(
            queue.delete(absent_key, &storage),
            Err(DelayedQueueError::NoRow(absent_key))
        );
    }
    assert_eq!(
        rows_in_order(&queue, &storage),
        vec![(key(120, 0), transfer(1))]
    );
    // A row is deleted once.
    assert_eq!(queue.delete(key(120, 0), &storage), Ok(()));
    assert_eq!(
        queue.delete(key(120, 0), &storage),
        Err(DelayedQueueError::NoRow(key(120, 0)))
    );
    assert_eq!(
        written_in_key_order(queue),
        vec![(
            StateRow::DelayedTransfer(key(120, 0), None),
            StateRow::DelayedTransfer(key(120, 0), Some(transfer(1))),
        )]
    );
}

#[test]
fn test_each_queue_error_says_what_is_wrong() {
    assert_eq!(
        DelayedQueueError::SequenceNumbersExhausted.to_string(),
        "every sequence number of the queue was given out"
    );
    assert_eq!(
        DelayedQueueError::KeyInUse(key(120, 5)).to_string(),
        "the queue holds a row under release time 120 and sequence number 5, which a new row \
         would take"
    );
    assert_eq!(
        DelayedQueueError::NoRow(key(120, 5)).to_string(),
        "the queue holds no row under release time 120 and sequence number 5"
    );
}

/// The release times of the generated rows: the least, the greatest and two between, so that
/// rows of the head and of the block share release times and the ends of the key space are
/// among them.
const RELEASE_TIMES: [u64; 4] = [0, 120, 180, u64::MAX];

/// The sequence numbers of a generated head's rows are below this, and its counter is here.
const NUM_HEAD_SEQUENCE_NUMBERS: u64 = 6;

/// One step of a block on the queue.
#[derive(Clone, Debug)]
enum QueueStep {
    /// A row put in at this release time, of this sender.
    Push {
        release_time: u64,
        sender_byte: u8,
    },
    /// The row at this position of the queue is deleted, counted from the head and wrapped
    /// around; with an empty queue, the least key, which holds no row.
    Delete {
        position: proptest::sample::Index,
    },
    /// This key is deleted, whether or not it holds a row.
    DeleteKey {
        release_time: u64,
        sequence_number: u64,
    },
    Checkpoint,
    Rollback,
}

fn generated_step() -> impl Strategy<Value = QueueStep> {
    let release_time = || proptest::sample::select(RELEASE_TIMES.to_vec());
    prop_oneof![
        4 => (release_time(), any::<u8>()).prop_map(|(release_time, sender_byte)| {
            QueueStep::Push { release_time, sender_byte }
        }),
        3 => any::<proptest::sample::Index>().prop_map(|position| QueueStep::Delete { position }),
        1 => (release_time(), 0..2 * NUM_HEAD_SEQUENCE_NUMBERS).prop_map(
            |(release_time, sequence_number)| QueueStep::DeleteKey {
                release_time,
                sequence_number,
            }
        ),
        1 => Just(QueueStep::Checkpoint),
        1 => Just(QueueStep::Rollback),
    ]
}

/// The rows of a head's queue: each sequence number below [`NUM_HEAD_SEQUENCE_NUMBERS`] is
/// free or has a row at one of [`RELEASE_TIMES`].
fn generated_head_rows() -> impl Strategy<Value = BTreeMap<DelayedTransferKey, DelayedTransfer>> {
    proptest::collection::btree_map(
        0..NUM_HEAD_SEQUENCE_NUMBERS,
        (
            proptest::sample::select(RELEASE_TIMES.to_vec()),
            any::<u8>(),
        ),
        0..=4,
    )
    .prop_map(|rows| {
        rows.into_iter()
            .map(|(sequence_number, (release_time, sender_byte))| {
                (key(release_time, sequence_number), transfer(sender_byte))
            })
            .collect()
    })
}

/// The queue as a plain ordered map with its counter: what a block's steps should leave.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueueModel {
    rows: BTreeMap<DelayedTransferKey, DelayedTransfer>,
    next_sequence_number: u64,
}

proptest! {
    /// Model: after every step of a block (rows put in, rows deleted, checkpoints and
    /// rollbacks) the queue in the block reads, from every key around its rows, as a plain
    /// ordered map given the same steps. Committed, the block's rows leave the storage
    /// holding that map; the rows as they were at the head then put the storage back.
    #[test]
    fn test_the_queue_in_a_block_reads_as_an_ordered_map_and_its_rows_commit_and_undo(
        head_rows in generated_head_rows(),
        steps in proptest::collection::vec(generated_step(), 0..24),
    ) {
        let head_rows: Vec<(DelayedTransferKey, DelayedTransfer)> = head_rows.into_iter().collect();
        let mut storage = head_with(&head_rows, NUM_HEAD_SEQUENCE_NUMBERS);
        let rows_at_head = storage.state_rows();
        let mut queue = DelayedQueueInBlock::new();
        let mut model = QueueModel {
            rows: head_rows.into_iter().collect(),
            next_sequence_number: NUM_HEAD_SEQUENCE_NUMBERS,
        };
        let mut model_at_checkpoint = model.clone();

        for step in steps {
            match step {
                QueueStep::Push { release_time, sender_byte } => {
                    let expected_key = key(release_time, model.next_sequence_number);
                    prop_assert_eq!(
                        queue.push(release_time, transfer(sender_byte), &storage),
                        Ok(expected_key)
                    );
                    model.rows.insert(expected_key, transfer(sender_byte));
                    model.next_sequence_number += 1;
                }
                QueueStep::Delete { .. } | QueueStep::DeleteKey { .. } => {
                    let deleted_key = match step {
                        QueueStep::Delete { position } if !model.rows.is_empty() => *model
                            .rows
                            .keys()
                            .nth(position.index(model.rows.len()))
                            .expect("an index below the number of rows"),
                        QueueStep::DeleteKey { release_time, sequence_number } => {
                            key(release_time, sequence_number)
                        }
                        _ => LEAST_KEY,
                    };
                    let expected = match model.rows.remove(&deleted_key) {
                        Some(_) => Ok(()),
                        None => Err(DelayedQueueError::NoRow(deleted_key)),
                    };
                    prop_assert_eq!(queue.delete(deleted_key, &storage), expected);
                }
                QueueStep::Checkpoint => {
                    queue.checkpoint();
                    model_at_checkpoint = model.clone();
                }
                QueueStep::Rollback => {
                    queue.rollback();
                    model = model_at_checkpoint.clone();
                }
            }
            // The whole queue in order, and the read from every key that could tell the two
            // apart: each row's key, the key after it, and the first key of each release
            // time.
            prop_assert_eq!(
                rows_in_order(&queue, &storage),
                model.rows.clone().into_iter().collect::<Vec<_>>()
            );
            let keys_to_read_from = model
                .rows
                .keys()
                .flat_map(|key| [Some(*key), key.successor()])
                .flatten()
                .chain(RELEASE_TIMES.map(|release_time| key(release_time, 0)));
            for from in keys_to_read_from {
                prop_assert_eq!(
                    queue.first_at_or_after(from, &storage),
                    model
                        .rows
                        .range(from..)
                        .next()
                        .map(|(key, delayed_transfer)| (*key, delayed_transfer.clone())),
                    "the first row from {:?}",
                    from
                );
            }
        }

        // Committed: the storage holds the model's queue and counter.
        let (rows, rows_before): (Vec<StateRow>, Vec<StateRow>) = queue.into_written().unzip();
        storage.write(rows.into_iter().map(WriteOp::PutStateRow).collect());
        let expected_rows: Vec<StateRow> = model
            .rows
            .iter()
            .map(|(key, delayed_transfer)| {
                StateRow::DelayedTransfer(*key, Some(delayed_transfer.clone()))
            })
            .chain([StateRow::DelayedSequence(model.next_sequence_number)])
            .collect();
        prop_assert_eq!(storage.state_rows(), expected_rows);
        // Undone: the storage is as it was at the head.
        storage.write(rows_before.into_iter().map(WriteOp::PutStateRow).collect());
        prop_assert_eq!(storage.state_rows(), rows_at_head);
    }
}
