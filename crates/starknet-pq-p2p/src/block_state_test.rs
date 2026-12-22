use crate::transaction::test_support::{configured, policy};
use starknet_pq_ledger_core::{CancelCount, Delay};

use super::*;
use crate::hash::{Digest, TxHash};
use crate::storage::{MemoryStorage, Storage, WriteOp};

#[test]
fn a_table_in_a_block_reads_the_head_once_and_then_what_the_block_wrote() {
    let mut table: TableInBlock<u8, u32> = TableInBlock::new();
    let mut num_reads_at_head = 0;
    let mut read_at_head = |value: u32| {
        num_reads_at_head += 1;
        value
    };
    // The first read of a row is the head's, and the next is not asked of the head again.
    assert_eq!(table.read(1, || read_at_head(10)), 10);
    assert_eq!(table.read(1, || read_at_head(99)), 10);
    // A written row reads as written, however often it is written.
    table.write(1, 11, || unreachable!("read before"));
    assert_eq!(table.read(1, || read_at_head(99)), 11);
    table.write(1, 12, || unreachable!("read before"));
    assert_eq!(table.read(1, || read_at_head(99)), 12);
    // Another row, read and never written.
    assert_eq!(table.read(2, || read_at_head(20)), 20);
    assert_eq!(num_reads_at_head, 2);
    // What the block wrote: the row once, as it is now and as it was at the head. The row
    // it only read is no part of it.
    assert_eq!(table.into_written().collect::<Vec<_>>(), vec![(1, 12, 10)]);
}

#[test]
fn a_write_of_a_row_the_block_never_read_keeps_its_value_at_the_head() {
    let mut table: TableInBlock<u8, u32> = TableInBlock::new();
    let mut num_reads_at_head = 0;
    let mut read_at_head = |value: u32| {
        num_reads_at_head += 1;
        value
    };
    // The first write asks the head once; the next write, and a read, do not ask again.
    table.write(1, 11, || read_at_head(10));
    table.write(1, 12, || read_at_head(99));
    assert_eq!(table.read(1, || read_at_head(99)), 12);
    // Taken back to the head's value, the row reads as the head has it.
    table.rollback();
    assert_eq!(table.read(1, || read_at_head(99)), 10);
    table.write(1, 13, || read_at_head(99));
    assert_eq!(num_reads_at_head, 1);
    assert_eq!(table.into_written().collect::<Vec<_>>(), vec![(1, 13, 10)]);
}

#[test]
fn a_table_in_a_block_that_wrote_nothing_has_written_nothing() {
    let mut table: TableInBlock<u8, u32> = TableInBlock::new();
    assert_eq!(table.read(1, || 10), 10);
    assert_eq!(table.into_written().count(), 0);
}

#[test]
fn a_rollback_takes_back_the_writes_since_the_checkpoint_and_no_others() {
    let mut table: TableInBlock<u8, u32> = TableInBlock::new();
    // Before the checkpoint: row 1 written, row 2 read.
    assert_eq!(table.read(1, || 10), 10);
    table.write(1, 11, || unreachable!("read before"));
    assert_eq!(table.read(2, || 20), 20);
    table.checkpoint();
    // After it: row 1 written twice more, row 2 written for the first time, row 3 read and
    // written, and row 4 written without a read.
    table.write(1, 12, || unreachable!("read before"));
    table.write(1, 13, || unreachable!("read before"));
    table.write(2, 21, || unreachable!("read before"));
    assert_eq!(table.read(3, || 30), 30);
    table.write(3, 31, || unreachable!("read before"));
    table.write(4, 41, || 40);
    table.rollback();
    // Row 1 is as the checkpoint left it, and rows 2 and 3 are the head's again, which is not
    // asked for a second time.
    assert_eq!(table.read(1, || unreachable!("written")), 11);
    assert_eq!(table.read(2, || unreachable!("read before")), 20);
    assert_eq!(table.read(3, || unreachable!("read before")), 30);
    assert_eq!(table.read(4, || unreachable!("written before")), 40);
    // A second rollback has nothing to take back.
    table.rollback();
    assert_eq!(table.into_written().collect::<Vec<_>>(), vec![(1, 11, 10)]);
}

#[test]
fn a_rollback_with_no_checkpoint_takes_back_every_write() {
    let mut table: TableInBlock<u8, u32> = TableInBlock::new();
    assert_eq!(table.read(1, || 10), 10);
    table.write(1, 11, || unreachable!("read before"));
    table.rollback();
    assert_eq!(table.read(1, || unreachable!("read before")), 10);
    assert_eq!(table.into_written().count(), 0);
}

fn address(byte: u8) -> Address {
    Address(Digest([byte; 32]))
}

#[test]
fn test_a_block_state_holds_the_tables_read_by_key_and_gives_their_undo_rows_in_key_order() {
    let executor = Executor::new(16);
    let storage = MemoryStorage::default();
    let mut state = BlockState::new(&executor, &storage);
    // An empty state reads as absent rows.
    assert_eq!(state.account(address(1)), AccountRecord::default());
    assert!(!state.account_exists(address(1)));
    assert_eq!(state.account_policy_state(address(1)), None);

    // One row of each of two tables is written, the higher address first.
    let funded = |balance: u128| AccountRecord {
        balance: starknet_pq_ledger_core::Amount(balance),
        ..AccountRecord::default()
    };
    assert_eq!(state.account(address(2)), AccountRecord::default());
    state.set_account(address(2), funded(5));
    state.set_account(address(1), funded(3));
    assert!(state.account_exists(address(1)));
    let policy = policy(&[9], Delay::Zero, vec![]);
    // An account with no row gets one.
    assert_eq!(state.account_policy_state(address(1)), None);
    let policy_state = configured(policy);
    state.set_account_policy_state(address(1), Some(policy_state.clone()));
    assert_eq!(
        state.account_policy_state(address(1)),
        Some(policy_state.clone())
    );

    // A transaction that fails is taken back, in every table: a row the block had written, and
    // rows it reads for the first time after the checkpoint.
    state.checkpoint();
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 10).unwrap();
    state.set_watcher(address(3), watcher.clone());
    assert_eq!(state.watcher(address(3)), &watcher);
    state.set_account(address(1), funded(99));
    state.set_account_policy_state(address(1), None);
    assert_eq!(state.account(address(3)), AccountRecord::default());
    state.set_account(address(3), funded(7));
    assert_eq!(state.account_policy_state(address(2)), None);
    state.set_account_policy_state(address(2), Some(policy_state.clone()));
    state.rollback();
    assert_eq!(state.watcher(address(3)), &WatcherState::default());
    assert_eq!(state.account(address(1)), funded(3));
    assert_eq!(
        state.account_policy_state(address(1)),
        Some(policy_state.clone())
    );
    assert_eq!(state.account(address(3)), AccountRecord::default());
    assert!(!state.account_exists(address(3)));
    assert_eq!(state.account_policy_state(address(2)), None);

    let (rows, rows_at_head) = state.into_rows();
    let mut rows = rows;
    rows.sort_by_key(StateRow::key);
    assert_eq!(
        rows,
        vec![
            StateRow::Account(address(1), funded(3)),
            StateRow::Account(address(2), funded(5)),
            StateRow::AccountPolicyState(address(1), Some(policy_state)),
        ]
    );
    // The undo record's rows: each as it was at the head, by table and then by key.
    assert_eq!(
        rows_at_head,
        vec![
            StateRow::Account(address(1), AccountRecord::default()),
            StateRow::Account(address(2), AccountRecord::default()),
            StateRow::AccountPolicyState(address(1), None),
        ]
    );
}

/// A transfer of 500 that the account at `sender` requested, which waits in the queue.
fn queued_transfer(sender: Address) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash(Digest([7; 32])),
        sender,
        1_000,
        CancelCount(0),
        1,
        starknet_pq_ledger_core::Transfers::new(vec![starknet_pq_ledger_core::Transfer {
            recipient: address(0xee),
            amount: starknet_pq_ledger_core::Amount(500),
        }])
        .expect("one transfer is a list of transfers"),
    )
    .expect("one record for one transfer")
}

#[test]
fn test_a_block_state_holds_the_queue_under_the_checkpoints_of_the_tables_and_gives_its_rows_last()
{
    const fn key(release_time: u64, sequence_number: u64) -> DelayedTransferKey {
        DelayedTransferKey {
            release_time,
            sequence_number,
        }
    }
    let executor = Executor::new(16);
    let mut storage = MemoryStorage::default();
    // The head's queue holds one transfer, which took sequence number 0.
    Storage::write(
        &mut storage,
        vec![
            WriteOp::PutStateRow(StateRow::DelayedTransfer(
                key(120, 0),
                Some(queued_transfer(address(1))),
            )),
            WriteOp::PutStateRow(StateRow::DelayedSequence(1)),
        ],
    );
    let mut state = BlockState::new(&executor, &storage);
    assert_eq!(
        state.first_delayed_transfer(key(0, 0)),
        Some((key(120, 0), queued_transfer(address(1))))
    );

    // A transaction puts a transfer in ahead of the head's and writes an account.
    assert_eq!(
        state.push_delayed_transfer(60, queued_transfer(address(2))),
        Ok(key(60, 1))
    );
    let funded = AccountRecord {
        balance: starknet_pq_ledger_core::Amount(5),
        ..AccountRecord::default()
    };
    state.set_account(address(2), funded.clone());
    assert_eq!(
        state.first_delayed_transfer(key(0, 0)),
        Some((key(60, 1), queued_transfer(address(2))))
    );

    // A transaction that fails is taken back in the queue as in the tables: the row it
    // deleted is back, the one it put in is gone, and its sequence number is free again.
    state.checkpoint();
    assert_eq!(state.delete_delayed_transfer(key(60, 1)), Ok(()));
    assert_eq!(state.delete_delayed_transfer(key(120, 0)), Ok(()));
    assert_eq!(
        state.push_delayed_transfer(180, queued_transfer(address(3))),
        Ok(key(180, 2))
    );
    state.set_account(address(2), AccountRecord::default());
    assert_eq!(
        state.first_delayed_transfer(key(0, 0)),
        Some((key(180, 2), queued_transfer(address(3))))
    );
    state.rollback();
    assert_eq!(state.account(address(2)), funded);
    assert_eq!(
        state.first_delayed_transfer(key(0, 0)),
        Some((key(60, 1), queued_transfer(address(2))))
    );
    assert_eq!(
        state.first_delayed_transfer(key(60, 2)),
        Some((key(120, 0), queued_transfer(address(1))))
    );
    assert_eq!(state.first_delayed_transfer(key(120, 1)), None);
    // A write the queue refuses changes nothing.
    assert_eq!(
        state.delete_delayed_transfer(key(180, 2)),
        Err(DelayedQueueError::NoRow(key(180, 2)))
    );

    let (rows, rows_at_head) = state.into_rows();
    let mut rows = rows;
    rows.sort_by_key(StateRow::key);
    assert_eq!(
        rows,
        vec![
            StateRow::Account(address(2), funded),
            StateRow::DelayedTransfer(key(60, 1), Some(queued_transfer(address(2)))),
            StateRow::DelayedSequence(2),
        ]
    );
    // The undo record's rows: the queue's after the tables', and its counter last.
    assert_eq!(
        rows_at_head,
        vec![
            StateRow::Account(address(2), AccountRecord::default()),
            StateRow::DelayedTransfer(key(60, 1), None),
            StateRow::DelayedSequence(1),
        ]
    );
}
