use crate::transaction::test_support::TEST_NETWORK;
use std::net::{IpAddr, Ipv4Addr};

use crate::transaction::test_support::{configured, first_row, policy};
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_ledger_core::{CancelCount, Delay, RoleLists};

use super::*;
use crate::authorization_record::{AuthorizationRecord, KeyBits};
use crate::block::test_support::{aux_pow, header};
use crate::chain_proof::ChainProof;
use crate::proven_range::ProvenRange;
use crate::transaction::test_support::{address, body, signed_by, signing_key, transaction};
use crate::transaction::{Amount, Nonce};

/// The middle one of three addresses, in address order.
fn median_address(mut addresses: [Address; 3]) -> Address {
    addresses.sort();
    addresses[1]
}

fn stored(parent: BlockHash, height: u64, work: u128) -> StoredHeader {
    StoredHeader {
        header: BlockHeader {
            height: Height(height),
            ..header(parent, height)
        },
        height: Height(height),
        total_work: Work::from(work),
        status: BlockStatus::Stored,
    }
}

#[test]
fn test_written_transactions_are_servable() {
    let mut storage = MemoryStorage::new();
    let tx = transaction(1, 0, 5, 2, 10);
    let tx_hash = tx.tx_hash(TEST_NETWORK);
    assert!(!storage.has_tx(tx_hash));
    storage.write(vec![WriteOp::PutTx {
        tx_hash: tx.tx_hash(TEST_NETWORK),
        transaction: tx.clone(),
    }]);
    assert!(storage.has_tx(tx_hash));
    assert_eq!(storage.tx(tx_hash), Some(tx));
    assert_eq!(storage.tx_hashes(), vec![tx_hash]);
    assert_eq!(storage.num_txs(), 1);
}

#[test]
fn blocks_reverse_index_and_status() {
    let mut storage = MemoryStorage::new();
    let first_tx = transaction(1, 0, 5, 2, 10);
    let second_tx = transaction(3, 0, 5, 2, 10);
    let first_entry = TxListEntry::of_transaction(&first_tx, TEST_NETWORK);
    let second_entry = TxListEntry::of_transaction(&second_tx, TEST_NETWORK);
    let (first, second) = (first_entry.tx_hash, second_entry.tx_hash);
    let block_a = stored(BlockHash::default(), 1, 2);
    let block_b = stored(BlockHash::default(), 2, 3);
    let (hash_a, hash_b) = (block_a.header.hash(), block_b.header.hash());
    storage.write(vec![
        WriteOp::PutBlock {
            block_hash: hash_a,
            stored: block_a,
            aux_pow: Some(Box::new(aux_pow(&block_a.header))),
            transactions: vec![signed(first_tx), signed(second_tx)],
        },
        WriteOp::PutBlock {
            block_hash: hash_b,
            stored: block_b,
            aux_pow: None,
            transactions: vec![BlockTx::Stored(second_entry.clone())],
        },
    ]);
    assert_eq!(storage.header(hash_a), Some(block_a));
    // An AuxPoW is kept with its block; a block written without one, as genesis is, has none.
    assert_eq!(storage.aux_pow(hash_a), Some(aux_pow(&block_a.header)));
    assert_eq!(storage.aux_pow(hash_b), None);
    assert_eq!(storage.aux_pow(BlockHash::from([9; 32])), None);
    assert_eq!(
        storage.block_txs(hash_a),
        Some(vec![first_entry, second_entry])
    );
    assert_eq!(storage.blocks_including(first), vec![(hash_a, 0)]);
    let mut including = storage.blocks_including(second);
    including.sort();
    let mut expected = vec![(hash_a, 1), (hash_b, 0)];
    expected.sort();
    assert_eq!(including, expected);
    assert_eq!(storage.headers().len(), 2);
    assert_eq!(storage.block_txs(BlockHash::default()), None);

    storage.write(vec![WriteOp::SetBlockStatus {
        block_hash: hash_b,
        status: BlockStatus::StateInvalid,
    }]);
    assert_eq!(
        storage.header(hash_b).unwrap().status,
        BlockStatus::StateInvalid
    );
    assert_eq!(storage.header(hash_a).unwrap().status, BlockStatus::Stored);
}

#[test]
fn block_undo_records_are_kept_per_block() {
    let mut storage = MemoryStorage::new();
    let (first, second) = (BlockHash::from([1; 32]), BlockHash::from([2; 32]));
    assert_eq!(storage.block_undo(first), None);
    let mut rows_before = vec![
        StateRow::Account(
            address(1),
            AccountRecord {
                balance: Amount(700),
                nonce: Nonce(3),
                waiting_fees: Amount(0),
            },
        ),
        StateRow::Account(address(2), AccountRecord::default()),
        StateRow::Account(address(9), AccountRecord::default()),
    ];
    rows_before.sort_by_key(StateRow::key);
    let undo = BlockUndo { rows_before };
    storage.write(vec![
        WriteOp::PutBlockUndo {
            block_hash: first,
            undo: undo.clone(),
        },
        WriteOp::PutBlockUndo {
            block_hash: second,
            undo: BlockUndo::default(),
        },
    ]);
    assert_eq!(storage.block_undo(first), Some(undo));
    assert_eq!(storage.block_undo(second), Some(BlockUndo::default()));
    assert_eq!(storage.num_block_undos(), 2);
    storage.write(vec![WriteOp::DeleteBlockUndo { block_hash: first }]);
    assert_eq!(storage.block_undo(first), None);
    assert_eq!(storage.num_block_undos(), 1);
    // Deleting a record that is not there changes nothing.
    storage.write(vec![WriteOp::DeleteBlockUndo { block_hash: first }]);
    assert_eq!(storage.num_block_undos(), 1);
}

#[test]
fn main_chain_head_accounts_and_peer_scores() {
    let mut storage = MemoryStorage::new();
    assert_eq!(storage.head(), None);
    let head = |byte: u8, height: u64| ChainHead {
        hash: BlockHash::from([byte; 32]),
        height: Height(height),
        total_work: Work::from(u128::from(height) + 1),
    };
    storage.write(vec![
        WriteOp::ConnectHead { head: head(0, 0) },
        WriteOp::ConnectHead { head: head(1, 1) },
    ]);
    assert_eq!(storage.head(), Some(head(1, 1)));
    assert_eq!(storage.main_chain_at(Height(1)), Some(head(1, 1).hash));
    storage.write(vec![WriteOp::DisconnectHead {
        new_head: head(0, 0),
    }]);
    assert_eq!(storage.head(), Some(head(0, 0)));
    assert_eq!(storage.main_chain_at(Height(1)), None);

    assert_eq!(storage.account(address(1)), AccountRecord::default());
    let record = AccountRecord {
        balance: Amount(50),
        nonce: Nonce(2),
        waiting_fees: Amount(0),
    };
    storage.write(vec![WriteOp::PutStateRow(StateRow::Account(
        address(1),
        record.clone(),
    ))]);
    assert_eq!(storage.account(address(1)), record);
    assert_eq!(storage.num_accounts(), 1);
    storage.write(vec![WriteOp::PutStateRow(StateRow::Account(
        address(1),
        AccountRecord::default(),
    ))]);
    assert_eq!(storage.num_accounts(), 0);

    let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    storage.write(vec![WriteOp::PutScore { ip, score: 16 }]);
    assert_eq!(storage.peer_scores(), vec![(ip, 16)]);
    storage.write(vec![WriteOp::DeleteScore { ip }]);
    assert_eq!(storage.peer_scores(), vec![]);
}

#[test]
fn a_state_row_with_the_absent_value_is_no_row_and_the_rows_read_in_key_order() {
    let record = |balance: u128, nonce: u64| AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        waiting_fees: Amount(0),
    };
    // A record with a nonce and no balance is a record: only the empty one is absent.
    let rows = [
        StateRow::Account(address(3), record(0, 1)),
        StateRow::Account(address(1), record(5, 0)),
        StateRow::Account(address(2), record(7, 2)),
    ];
    assert!(rows.iter().all(|row| !row.is_absent()));
    let absent = StateRow::Account(address(2), AccountRecord::default());
    assert!(absent.is_absent());
    assert_eq!(absent.key(), StateRowKey::Account(address(2)));
    assert_eq!(absent.key(), rows[2].key());

    let mut storage = MemoryStorage::new();
    assert_eq!(storage.state_rows(), vec![]);
    storage.write(rows.iter().cloned().map(WriteOp::PutStateRow).collect());
    let mut in_key_order = rows.to_vec();
    in_key_order.sort_by_key(StateRow::key);
    assert_eq!(storage.state_rows(), in_key_order);
    // Key order is address order.
    let keys: Vec<StateRowKey> = storage.state_rows().iter().map(StateRow::key).collect();
    assert_eq!(
        keys,
        vec![
            StateRowKey::Account(address(1).min(address(2)).min(address(3))),
            StateRowKey::Account(median_address([address(1), address(2), address(3)])),
            StateRowKey::Account(address(1).max(address(2)).max(address(3))),
        ]
    );

    // The absent value deletes the row, and deleting it again changes nothing.
    for _ in 0..2 {
        storage.write(vec![WriteOp::PutStateRow(absent.clone())]);
        assert_eq!(storage.account(address(2)), AccountRecord::default());
        assert_eq!(storage.num_accounts(), 2);
        assert_eq!(
            storage.state_rows(),
            in_key_order
                .iter()
                .filter(|row| row.key() != absent.key())
                .cloned()
                .collect::<Vec<_>>()
        );
    }
}

fn signed(transaction: Transaction) -> BlockTx {
    BlockTx::Signed {
        tx_hash: transaction.tx_hash(TEST_NETWORK),
        transaction,
    }
}

#[test]
fn test_a_proven_entry_keeps_its_body_when_signatures_are_restored_or_replaced() {
    let mut storage = MemoryStorage::new();
    let tx = transaction(1, 0, 5, 2, 10);
    let entry = TxListEntry::of_transaction(&tx, TEST_NETWORK);
    let tx_hash = entry.tx_hash;
    let after = BlockHash::from([4; 32]);
    let block = stored(after, 1, 2);
    let block_hash = block.header.hash();
    storage.write(vec![WriteOp::PutBlock {
        block_hash,
        stored: block,
        aux_pow: None,
        transactions: vec![BlockTx::Proven {
            entry: entry.clone(),
            body: tx.body.clone(),
            after,
        }],
    }]);
    assert!(storage.has_tx(tx_hash));
    assert_eq!(storage.tx_hashes(), vec![tx_hash]);
    assert_eq!(storage.block_txs(block_hash), Some(vec![entry.clone()]));
    for _ in 0..2 {
        assert_eq!(storage.tx(tx_hash), None);
        assert_eq!(storage.block_copies(block_hash), None);
        assert_eq!(storage.tx_body(tx_hash), Some(tx.body.clone()));
        assert_eq!(storage.required_proof(&entry), Some(after));
        assert_eq!(storage.num_txs(), 1);
        storage.write(vec![WriteOp::PutTx {
            tx_hash,
            transaction: tx.clone(),
        }]);
        assert_eq!(storage.tx(tx_hash), Some(tx.clone()));
        assert_eq!(storage.tx_body(tx_hash), Some(tx.body.clone()));
        assert_eq!(storage.required_proof(&entry), None);
        assert_eq!(storage.num_txs(), 1);
        storage.write(vec![WriteOp::MarkProven {
            entry: entry.clone(),
            after,
        }]);
    }
}

#[test]
#[should_panic(expected = "a block must supply each body and entry it does not reuse")]
fn test_an_existing_body_cannot_supply_a_missing_entry() {
    let mut storage = MemoryStorage::new();
    let tx = transaction(1, 0, 5, 2, 10);
    let other_copy = signed_by(3, tx.body.clone());
    let block = stored(BlockHash::default(), 1, 2);
    storage.write(vec![
        WriteOp::PutTx {
            tx_hash: tx.tx_hash(TEST_NETWORK),
            transaction: tx,
        },
        WriteOp::PutBlock {
            block_hash: block.header.hash(),
            stored: block,
            aux_pow: None,
            transactions: vec![BlockTx::Stored(TxListEntry::of_transaction(
                &other_copy,
                TEST_NETWORK,
            ))],
        },
    ]);
}

#[test]
fn test_blocks_share_only_entries_with_the_same_sender_and_guardian_keys() {
    let mut storage = MemoryStorage::new();
    let first = transaction(1, 0, 5, 2, 10);
    let second = transaction(4, 0, 5, 2, 10);
    let first_copies = [first, second.clone(), co_signed(9)];
    let other_copies = [signed_by(3, body(1, 0, 5, 2, 10)), second, co_signed(3)];
    let first_block = stored(BlockHash::default(), 1, 2);
    let other_block = stored(BlockHash::from([1; 32]), 1, 2);
    let first_hash = first_block.header.hash();
    let other_hash = other_block.header.hash();
    assert_eq!(storage.block_copies(first_hash), None);
    for (block, copies) in [(first_block, &first_copies), (other_block, &other_copies)] {
        storage.write(vec![WriteOp::PutBlock {
            block_hash: block.header.hash(),
            stored: block,
            aux_pow: None,
            transactions: copies.iter().cloned().map(signed).collect(),
        }]);
    }
    assert_eq!(storage.num_txs(), 3);
    assert_eq!(storage.txs.len(), 5);
    assert_eq!(
        storage.block_copies(first_hash),
        Some(first_copies.to_vec())
    );
    assert_eq!(
        storage.block_copies(other_hash),
        Some(other_copies.to_vec())
    );
    let [first, _, _] = &first_copies;
    let entry = TxListEntry::of_transaction(first, TEST_NETWORK);
    storage.write(vec![WriteOp::MarkProven {
        entry: entry.clone(),
        after: BlockHash::default(),
    }]);
    assert_eq!(storage.block_copies(first_hash), None);
    assert_eq!(
        storage.block_copies(other_hash),
        Some(other_copies.to_vec())
    );
    storage.write(vec![WriteOp::PutTx {
        tx_hash: entry.tx_hash,
        transaction: first.clone(),
    }]);
    assert_eq!(
        storage.block_copies(first_hash),
        Some(first_copies.to_vec())
    );
    assert_eq!(
        storage.block_copies(other_hash),
        Some(other_copies.to_vec())
    );
}

#[test]
fn account_policy_states_are_rows_of_their_own_table() {
    let mut storage = MemoryStorage::new();
    // Named in address order, the order the rows of a table read back in.
    let mut addresses = [address(1), address(2)];
    addresses.sort();
    let [first, second] = addresses;
    assert_eq!(storage.account_policy_state(first), None);
    let record = |balance: u128, nonce: u64| AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        waiting_fees: Amount(0),
    };

    // A row without a pending change, and one with a count and a pending change.
    let first_policy_state = configured(policy(&[7], Delay::Zero, vec![]));
    let base = configured(policy(&[8], Delay::TenMinutes, vec![]));
    let second_policy_state = AccountPolicyState::request(
        Some(&base),
        policy(&[8], Delay::Zero, vec![]),
        first_row(),
        1000,
        |_| unreachable!(),
    )
    .unwrap();
    let rows = [
        StateRow::AccountPolicyState(second, Some(second_policy_state.clone())),
        StateRow::AccountPolicyState(first, Some(first_policy_state.clone())),
        StateRow::Account(first, record(500, 1)),
    ];
    assert!(rows.iter().all(|row| !row.is_absent()));
    storage.write(rows.iter().cloned().map(WriteOp::PutStateRow).collect());
    assert_eq!(
        storage.account_policy_state(first),
        Some(first_policy_state.clone())
    );
    assert_eq!(
        storage.account_policy_state(second),
        Some(second_policy_state.clone())
    );
    // The tables are apart: a policy is no account record, and the account's record does
    // not stand in for a policy it never set.
    assert_eq!(storage.account(first), record(500, 1));
    assert_eq!(storage.account(second), AccountRecord::default());
    assert_eq!(storage.num_accounts(), 1);
    assert_eq!(storage.account_policy_state(address(3)), None);
    // Rows read by table, then by key: the accounts before the policies.
    assert_eq!(
        storage.state_rows(),
        vec![
            StateRow::Account(first, record(500, 1)),
            StateRow::AccountPolicyState(first, Some(first_policy_state)),
            StateRow::AccountPolicyState(second, Some(second_policy_state.clone())),
        ]
    );

    // A write replaces a row, and the absent value deletes it and nothing else.
    let replaced = configured(policy(&[9], Delay::TenMinutes, vec![]));
    let absent = StateRow::AccountPolicyState(second, None);
    assert!(absent.is_absent());
    storage.write(vec![WriteOp::PutStateRow(StateRow::AccountPolicyState(
        first,
        Some(replaced.clone()),
    ))]);
    assert_eq!(storage.account_policy_state(first), Some(replaced.clone()));
    assert_eq!(
        storage.account_policy_state(second),
        Some(second_policy_state)
    );
    for _ in 0..2 {
        storage.write(vec![WriteOp::PutStateRow(absent.clone())]);
        assert_eq!(storage.account_policy_state(second), None);
        assert_eq!(
            storage.state_rows(),
            vec![
                StateRow::Account(first, record(500, 1)),
                StateRow::AccountPolicyState(first, Some(replaced.clone())),
            ]
        );
    }
}

#[test]
fn state_row_keys_order_by_table_then_by_key() {
    let (low, high) = ([0; 32], [0xff; 32]);
    let keys = [
        StateRowKey::Account(Address::from(low)),
        StateRowKey::Account(Address::from(high)),
        StateRowKey::AccountPolicyState(Address::from(low)),
        StateRowKey::AccountPolicyState(Address::from(high)),
        // The queue's rows by release time, then by sequence number.
        StateRowKey::DelayedTransfer(queue_key(0, 0)),
        StateRowKey::DelayedTransfer(queue_key(0, u64::MAX)),
        StateRowKey::DelayedTransfer(queue_key(1, 0)),
        StateRowKey::DelayedTransfer(queue_key(u64::MAX, u64::MAX)),
        StateRowKey::DelayedSequence,
    ];
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]), "{keys:?}");
    assert_eq!(
        StateRow::AccountPolicyState(Address::from(low), None).key(),
        keys[2]
    );
    assert_eq!(
        StateRow::DelayedTransfer(queue_key(1, 0), None).key(),
        keys[6]
    );
    assert_eq!(StateRow::DelayedSequence(9).key(), keys[8]);
}

fn queue_key(release_time: u64, sequence_number: u64) -> DelayedTransferKey {
    DelayedTransferKey {
        release_time,
        sequence_number,
    }
}

/// A transfer of 500 that the account of `sender_byte` requested, which waits.
fn queued_transfer(sender_byte: u8) -> DelayedTransfer {
    DelayedTransfer::new(
        TxHash::from([sender_byte; 32]),
        address(sender_byte),
        1_000,
        CancelCount(0),
        Amount(0),
        1,
        starknet_pq_ledger_core::Transfers::new(vec![starknet_pq_ledger_core::Transfer {
            recipient: address(0xee),
            amount: Amount(500),
        }])
        .expect("one transfer is a list of transfers"),
    )
    .expect("one record for one transfer")
}

#[test]
fn test_the_queue_of_delayed_transfers_reads_in_key_order_from_any_key() {
    let mut storage = MemoryStorage::new();
    let head = queue_key(0, 0);
    assert_eq!(storage.first_delayed_transfer(head), None);
    assert_eq!(storage.next_delayed_sequence_number(), 0);

    // Written out of order: two transfers of one release time, and one of a later time that
    // took its sequence number before them.
    let rows = [
        StateRow::DelayedTransfer(queue_key(120, 2), Some(queued_transfer(3))),
        StateRow::DelayedTransfer(queue_key(180, 0), Some(queued_transfer(1))),
        StateRow::DelayedTransfer(queue_key(120, 1), Some(queued_transfer(2))),
        StateRow::DelayedSequence(3),
    ];
    assert!(rows.iter().all(|row| !row.is_absent()));
    storage.write(rows.iter().cloned().map(WriteOp::PutStateRow).collect());
    assert_eq!(storage.next_delayed_sequence_number(), 3);
    // The head is the earliest release time's lowest sequence number.
    assert_eq!(
        storage.first_delayed_transfer(head),
        Some((queue_key(120, 1), queued_transfer(2)))
    );
    // A read at a key gives its row; one past it gives the next row, across release times.
    for (from, first) in [
        (queue_key(120, 1), Some(queue_key(120, 1))),
        (queue_key(120, 2), Some(queue_key(120, 2))),
        (queue_key(120, 3), Some(queue_key(180, 0))),
        (queue_key(121, 0), Some(queue_key(180, 0))),
        (queue_key(180, 0), Some(queue_key(180, 0))),
        (queue_key(180, 1), None),
        (queue_key(u64::MAX, u64::MAX), None),
    ] {
        assert_eq!(
            storage.first_delayed_transfer(from).map(|(key, _)| key),
            first,
            "the first row at or after {from:?}"
        );
    }
    // Rows read by table, then by key: the queue in its order, then its counter.
    assert_eq!(
        storage.state_rows(),
        vec![
            StateRow::DelayedTransfer(queue_key(120, 1), Some(queued_transfer(2))),
            StateRow::DelayedTransfer(queue_key(120, 2), Some(queued_transfer(3))),
            StateRow::DelayedTransfer(queue_key(180, 0), Some(queued_transfer(1))),
            StateRow::DelayedSequence(3),
        ]
    );

    // The absent value deletes a row and nothing else, and the counter back at 0 is no row.
    let absent = StateRow::DelayedTransfer(queue_key(120, 1), None);
    assert!(absent.is_absent());
    assert!(StateRow::DelayedSequence(0).is_absent());
    for _ in 0..2 {
        storage.write(vec![
            WriteOp::PutStateRow(absent.clone()),
            WriteOp::PutStateRow(StateRow::DelayedSequence(0)),
        ]);
        assert_eq!(
            storage.first_delayed_transfer(head),
            Some((queue_key(120, 2), queued_transfer(3)))
        );
        assert_eq!(storage.next_delayed_sequence_number(), 0);
        assert_eq!(
            storage.state_rows(),
            vec![
                StateRow::DelayedTransfer(queue_key(120, 2), Some(queued_transfer(3))),
                StateRow::DelayedTransfer(queue_key(180, 0), Some(queued_transfer(1))),
            ]
        );
    }
    // A write replaces the row under its key, and the greatest key and number are rows as any.
    storage.write(vec![
        WriteOp::PutStateRow(StateRow::DelayedTransfer(
            queue_key(120, 2),
            Some(queued_transfer(9)),
        )),
        WriteOp::PutStateRow(StateRow::DelayedTransfer(
            queue_key(u64::MAX, u64::MAX),
            Some(queued_transfer(4)),
        )),
        WriteOp::PutStateRow(StateRow::DelayedSequence(u64::MAX)),
    ]);
    assert_eq!(
        storage.first_delayed_transfer(head),
        Some((queue_key(120, 2), queued_transfer(9)))
    );
    assert_eq!(
        storage.first_delayed_transfer(queue_key(180, 1)),
        Some((queue_key(u64::MAX, u64::MAX), queued_transfer(4)))
    );
    assert_eq!(storage.next_delayed_sequence_number(), u64::MAX);
}

#[test]
fn the_proven_chain_is_kept_by_range_start_block_and_checkpoint_height() {
    let (genesis_hash, first_hash) = (BlockHash::from([1; 32]), BlockHash::from([2; 32]));
    let range = ProvenRange {
        after: genesis_hash,
        last: first_hash,
        last_height: Height(5),
        num_entries: 2,
        digest: ProofOutput([3; 32]),
    };
    let proof_at = |last_height: u64, byte: u8| ChainProof {
        format: 0,
        last: first_hash,
        last_height: Height(last_height),
        output: ProofOutput([byte; 32]),
        proof: ProofBytes::new(vec![byte; 8]).expect("under the cap"),
    };
    let records = vec![
        AuthorizationRecord::Covered {
            owner_keys: KeyBits::from_bits(0b1).unwrap(),
            custody_keys: KeyBits::NONE,
        },
        AuthorizationRecord::NotCovered,
    ];
    let mut storage = MemoryStorage::new();
    assert_eq!(storage.proven_range(genesis_hash), None);
    assert_eq!(storage.block_records(first_hash), None);
    assert_eq!(storage.checkpoint_heights(), vec![]);
    assert_eq!(storage.chain_proof(), None);

    storage.write(vec![
        WriteOp::PutProvenRange { range },
        WriteOp::PutBlockRecords {
            block_hash: first_hash,
            records: records.clone(),
        },
        // Written out of order: read back by height.
        WriteOp::PutCheckpoint {
            chain_proof: proof_at(9, 9),
        },
        WriteOp::PutCheckpoint {
            chain_proof: proof_at(5, 5),
        },
        WriteOp::PutChainProof {
            chain_proof: proof_at(9, 9),
        },
    ]);
    assert_eq!(storage.proven_range(genesis_hash), Some(range));
    // A range is keyed by the block before it, not by its last block.
    assert_eq!(storage.proven_range(first_hash), None);
    assert_eq!(storage.block_records(first_hash), Some(records));
    assert_eq!(storage.checkpoint_heights(), vec![Height(5), Height(9)]);
    assert_eq!(storage.checkpoint(Height(5)), Some(proof_at(5, 5)));
    assert_eq!(storage.checkpoint(Height(6)), None);
    assert_eq!(storage.chain_proof(), Some(proof_at(9, 9)));

    // The latest chain proof is replaced; a checkpoint stays until it is deleted.
    storage.write(vec![
        WriteOp::PutChainProof {
            chain_proof: proof_at(12, 12),
        },
        WriteOp::DeleteCheckpoint {
            last_height: Height(9),
        },
        WriteOp::DeleteProvenRange {
            after: genesis_hash,
        },
        WriteOp::DeleteBlockRecords {
            block_hash: first_hash,
        },
    ]);
    assert_eq!(storage.chain_proof(), Some(proof_at(12, 12)));
    assert_eq!(storage.checkpoint_heights(), vec![Height(5)]);
    assert_eq!(storage.proven_range(genesis_hash), None);
    assert_eq!(storage.block_records(first_hash), None);
    storage.write(vec![WriteOp::DeleteChainProof]);
    assert_eq!(storage.chain_proof(), None);
}

/// A transfer of test account 5 that the account's key and test account `guardian`'s key
/// co-signed. Its hash does not depend on `guardian`.
fn co_signed(guardian: u8) -> Transaction {
    let co_signed_body = body(5, 0, 5, 2, 10);
    let tx_hash = co_signed_body.tx_hash(TEST_NETWORK);
    Transaction {
        body: co_signed_body,
        authorization: RoleLists::from_single_signers(
            Some(signing_key(5).authorize_tx(&tx_hash)),
            Some(signing_key(guardian).authorize_tx(&tx_hash)),
        ),
    }
}
