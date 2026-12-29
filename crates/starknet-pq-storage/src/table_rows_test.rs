use proptest::prelude::*;
use starknet_pq_ledger_core::{
    Amount, CancelCount, Delay, Digest, GasAmount, PublicKey, RoleLists, SignatureScheme,
};
use starknet_pq_p2p::finality::{FinalityState, FirstLock, LockReason, PendingPin};
use starknet_pq_p2p::hash::{Address, TxHash};
use starknet_pq_p2p::release_outcome::{ReleaseEffect, ReleaseListEntry};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::upgrades::Upgrade;
use starknet_pq_pow::compact_target::CompactTarget;

use super::*;
use crate::generated_state_rows::{
    account_policy_state, generated_account_policy_state, generated_queue_key,
    generated_queued_transfer, generated_watcher, queue_key, queued_transfer,
};

fn stored_header(status: BlockStatus) -> StoredHeader {
    stored_header_from(status, ArrivalSource::Live)
}

fn stored_header_from(status: BlockStatus, source: ArrivalSource) -> StoredHeader {
    StoredHeader {
        header: BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: BlockHash::from([7; 32]),
            height: Height(3),
            tx_list_commitment: Digest([8; 32]),
            release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
            gas_used: GasAmount(9),
            reward_address: Address::from([11; 32]),
            timestamp: 12,
            difficulty_target: CompactTarget::from_bits(0x1d00_ffff).unwrap(),
        },
        height: Height(15),
        // Above 2^128, so that all 32 bytes of the work are in the row.
        total_work: Work::from_be_bytes([0xa5; 32]),
        status,
        arrival: Arrival {
            time_secs: 0x0102_0304_0506_0708,
            source,
        },
        validated_secs: Some(0),
    }
}

#[test]
fn a_stored_header_round_trips_with_each_status_and_arrival_source() {
    for (status, source) in [
        (BlockStatus::HeaderOnly, ArrivalSource::Live),
        (BlockStatus::Stored, ArrivalSource::Synced),
        (BlockStatus::StateInvalid, ArrivalSource::Live),
    ] {
        // A header held alone has no validated time.
        let stored = StoredHeader {
            validated_secs: (status != BlockStatus::HeaderOnly).then_some(0x1112_1314_1516_1718),
            ..stored_header_from(status, source)
        };
        let bytes = encode_stored_header(&stored);
        let mut reader = Reader::new(&bytes);
        assert_eq!(decode_stored_header(&mut reader), Ok(stored));
        assert_eq!(reader.remaining_len(), 0);
    }
}

/// The bytes of a stored header's row after its status: the arrival's time and source, the
/// mark of a validated time, and that time.
const BYTES_AFTER_STATUS: usize = 8 + 1 + 1 + 8;

#[test]
fn a_stored_header_with_an_unknown_status_source_or_mark_is_refused() {
    let bytes = encode_stored_header(&stored_header(BlockStatus::Stored));
    let status_at = bytes.len() - BYTES_AFTER_STATUS - 1;
    for (offset, type_name, tag) in [
        (status_at, "BlockStatus", 3),
        (status_at + 9, "ArrivalSource", 2),
        (status_at + 10, "validated time", 2),
    ] {
        let mut changed = bytes.clone();
        changed[offset] = tag;
        assert_eq!(
            decode_stored_header(&mut Reader::new(&changed)),
            Err(DecodeError::UnknownTag { type_name, tag })
        );
    }
}

#[test]
fn a_stored_header_cut_within_its_arrival_or_its_validated_time_is_refused() {
    let bytes = encode_stored_header(&stored_header(BlockStatus::Stored));
    for len in bytes.len() - BYTES_AFTER_STATUS..bytes.len() {
        assert!(
            matches!(
                decode_stored_header(&mut Reader::new(&bytes[..len])),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "a prefix of {len} bytes"
        );
    }
}

#[test]
fn test_a_proven_mark_holds_exactly_the_range_start() {
    let after = BlockHash::from([7; 32]);
    let mut bytes = encode_authorization(&StoredAuthorization::Proven(after));
    assert_eq!(bytes, [&[0xff][..], &after.as_bytes()[..]].concat());
    assert_eq!(decode_proven_mark(&bytes), Ok(Some(after)));
    assert_eq!(
        decode_proven_mark(&bytes[..32]),
        Err(DecodeError::UnexpectedEnd {
            needed: 32,
            remaining: 31
        })
    );
    bytes.push(0);
    assert_eq!(
        decode_proven_mark(&bytes),
        Err(DecodeError::TrailingBytes { num_bytes: 1 })
    );
    let max_sender_count = u8::try_from(MAX_LOGICAL_KEYS).unwrap();
    assert_eq!(decode_proven_mark(&[max_sender_count]), Ok(None));
    for tag in [max_sender_count.checked_add(1).unwrap(), 0xfe] {
        bytes[0] = tag;
        assert_eq!(
            decode_proven_mark(&bytes),
            Err(DecodeError::UnknownTag {
                type_name: "stored authorization",
                tag
            })
        );
    }
    assert_eq!(
        decode_proven_mark(&[]),
        Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        })
    );
}

#[test]
fn test_a_block_releases_row_records_each_hash_and_local_effect() {
    let releases = vec![
        ReleaseListEntry {
            tx_hash: TxHash::from([1; 32]),
            effect: ReleaseEffect::Released,
        },
        ReleaseListEntry {
            tx_hash: TxHash::from([2; 32]),
            effect: ReleaseEffect::Rescheduled {
                release_time: 0x0102_0304_0506_0708,
            },
        },
    ];
    let bytes = encode_block_releases(&releases);
    let mut expected = vec![2, 0, 0, 0];
    expected.extend_from_slice(&[1; 32]);
    expected.push(0);
    expected.extend_from_slice(&[2; 32]);
    expected.push(1);
    expected.extend_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes());
    assert_eq!(bytes, expected);
    assert_eq!(
        decode_block_releases(&mut Reader::new(&bytes)),
        Ok(releases)
    );
    assert_eq!(encode_block_releases(&[]), vec![0, 0, 0, 0]);
    assert_eq!(
        decode_block_releases(&mut Reader::new(&[0, 0, 0, 0])),
        Ok(vec![])
    );
    // A row cut short within the reschedule's time does not decode.
    assert_eq!(
        decode_block_releases(&mut Reader::new(&bytes[..bytes.len() - 1])),
        Err(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        })
    );
}

#[test]
fn a_chain_head_and_a_transaction_hash_list_round_trip() {
    let head = ChainHead {
        hash: BlockHash::from([1; 32]),
        height: Height(2),
        total_work: Work::from(3),
    };
    assert_eq!(
        decode_chain_head(&mut Reader::new(&encode_chain_head(&head))),
        Ok(head)
    );
    let key = |byte| PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap();
    let owner_only = TxListEntry {
        tx_hash: TxHash::from([4; 32]),
        keys: RoleLists::from_single_signers(Some(key(6)), None),
    };
    let co_signed = TxListEntry {
        tx_hash: TxHash::from([5; 32]),
        keys: RoleLists::from_single_signers(Some(key(7)), Some(key(8))),
    };
    for tx_list in [vec![], vec![owner_only, co_signed]] {
        let row = encode_tx_list(&tx_list);
        assert_eq!(
            row.len(),
            4 + tx_list
                .iter()
                .map(|entry| entry.encode().len())
                .sum::<usize>()
        );
        assert_eq!(decode_tx_list(&mut Reader::new(&row)), Ok(tx_list));
    }
}

#[test]
fn test_account_row_is_the_balance_nonce_waiting_fees_and_cancel_count_in_44_bytes() {
    let value = AccountRecord {
        waiting_fees: Amount(0x0405),
        cancel_count: CancelCount(0x0607),
        ..account(0x0102, 3)
    };
    let bytes = encode_account(&value);
    assert_eq!(
        bytes,
        [
            0x0102u128.to_le_bytes().as_slice(),
            3u64.to_le_bytes().as_slice(),
            0x0405u128.to_le_bytes().as_slice(),
            0x0607u32.to_le_bytes().as_slice()
        ]
        .concat()
    );
    assert_eq!(bytes.len(), 44);
    assert_eq!(decode_account(&mut Reader::new(&bytes)), Ok(value));
    for len in 0..bytes.len() {
        assert!(matches!(
            decode_account(&mut Reader::new(&bytes[..len])),
            Err(DecodeError::UnexpectedEnd { .. })
        ));
    }
}

fn account(balance: u128, nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        ..AccountRecord::default()
    }
}

fn sample_block_undo() -> BlockUndo {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 1).unwrap();
    BlockUndo {
        rows_before: vec![
            StateRow::Account(Address(Digest([1; 32])), account(700, 3)),
            StateRow::Account(Address(Digest([2; 32])), account(u128::MAX, u64::MAX)),
            StateRow::Account(Address(Digest([3; 32])), AccountRecord::default()),
            StateRow::Account(Address(Digest([4; 32])), AccountRecord::default()),
            StateRow::AccountPolicyState(Address(Digest([1; 32])), Some(account_policy_state(1))),
            StateRow::AccountPolicyState(Address(Digest([5; 32])), None),
            StateRow::DelayedTransfer(queue_key(120, 1), Some(queued_transfer(1))),
            StateRow::DelayedTransfer(queue_key(120, 2), None),
            StateRow::DelayedTransfer(queue_key(u64::MAX, 0), Some(queued_transfer(8))),
            StateRow::DelayedSequence(2),
            StateRow::Watcher(Address::from([6; 32]), watcher),
        ],
    }
}

fn decode_whole_block_undo(bytes: &[u8]) -> Result<BlockUndo, BlockUndoDecodeError> {
    let mut reader = Reader::new(bytes);
    let undo = decode_block_undo(&mut reader)?;
    match reader.remaining_len() {
        0 => Ok(undo),
        num_bytes => Err(DecodeError::TrailingBytes { num_bytes }.into()),
    }
}

/// The encoding of an undo record of `entries`, each already encoded.
fn block_undo_bytes(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = u32::try_from(entries.len()).unwrap().to_le_bytes().to_vec();
    for entry in entries {
        bytes.extend_from_slice(entry);
    }
    bytes
}

/// The tags of the state tables in an undo entry.
const ACCOUNTS: u8 = 0;
const ACCOUNT_POLICY_STATES: u8 = 1;
const DELAYED_TRANSFERS: u8 = 2;
const DELAYED_META: u8 = 3;
const WATCHER_HISTORY: u8 = 4;

/// An entry of the table tagged `table` at the key of 32 bytes `key_byte`, whose row was
/// absent before the block.
fn absent_entry_of(table: u8, key_byte: u8) -> Vec<u8> {
    let mut entry = vec![table];
    entry.extend_from_slice(&[key_byte; 32]);
    entry.push(0);
    entry
}

/// An entry of the table tagged `table` at the key of 32 bytes `key_byte`, whose row was
/// `row` before the block.
fn present_entry_of(table: u8, key_byte: u8, row: &[u8]) -> Vec<u8> {
    let mut entry = vec![table];
    entry.extend_from_slice(&[key_byte; 32]);
    entry.push(1);
    entry.extend_from_slice(&u32::try_from(row.len()).unwrap().to_le_bytes());
    entry.extend_from_slice(row);
    entry
}

/// The start of an entry of the `delayed_transfers` table: its tag, then the key of 16 bytes,
/// the release time before the sequence number, each big-endian.
fn queue_entry_start(release_time: u64, sequence_number: u64) -> Vec<u8> {
    let mut entry = vec![DELAYED_TRANSFERS];
    entry.extend_from_slice(&release_time.to_be_bytes());
    entry.extend_from_slice(&sequence_number.to_be_bytes());
    entry
}

/// An entry of the `delayed_transfers` table whose row was absent before the block.
fn absent_queue_entry(release_time: u64, sequence_number: u64) -> Vec<u8> {
    let mut entry = queue_entry_start(release_time, sequence_number);
    entry.push(0);
    entry
}

/// An entry of the `delayed_transfers` table whose row was `row` before the block.
fn present_queue_entry(release_time: u64, sequence_number: u64, row: &[u8]) -> Vec<u8> {
    let mut entry = queue_entry_start(release_time, sequence_number);
    entry.push(1);
    entry.extend_from_slice(&u32::try_from(row.len()).unwrap().to_le_bytes());
    entry.extend_from_slice(row);
    entry
}

/// The entry of the `delayed_meta` table, which has one row and so no key, whose row was
/// absent before the block.
fn absent_sequence_entry() -> Vec<u8> {
    vec![DELAYED_META, 0]
}

/// The entry of the `delayed_meta` table whose row was `row` before the block.
fn present_sequence_entry(row: &[u8]) -> Vec<u8> {
    let mut entry = vec![DELAYED_META, 1];
    entry.extend_from_slice(&u32::try_from(row.len()).unwrap().to_le_bytes());
    entry.extend_from_slice(row);
    entry
}

/// An entry of the `accounts` table whose row was absent before the block.
fn absent_entry(address_byte: u8) -> Vec<u8> {
    absent_entry_of(ACCOUNTS, address_byte)
}

/// An entry of the `accounts` table whose row was `row` before the block.
fn present_entry(address_byte: u8, row: &[u8]) -> Vec<u8> {
    present_entry_of(ACCOUNTS, address_byte, row)
}

#[test]
fn a_block_undo_round_trips_with_and_without_records() {
    let empty = BlockUndo::default();
    let bytes = encode_block_undo(&empty);
    assert_eq!(bytes, [0u8; 4]);
    assert_eq!(decode_whole_block_undo(&bytes), Ok(empty));

    let undo = sample_block_undo();
    let bytes = encode_block_undo(&undo);
    let mut reader = Reader::new(&bytes);
    assert_eq!(decode_block_undo(&mut reader), Ok(undo));
    assert_eq!(reader.remaining_len(), 0);
}

#[test]
fn a_block_undo_is_a_count_then_per_entry_a_table_tag_a_key_and_the_earlier_value() {
    let undo = BlockUndo {
        rows_before: vec![
            StateRow::Account(Address(Digest([0xa1; 32])), account(0x0102, 3)),
            StateRow::Account(Address(Digest([0xa2; 32])), AccountRecord::default()),
        ],
    };
    let mut expected = vec![2, 0, 0, 0];
    // The first entry: the `accounts` table, the address, the mark of a row that existed,
    // and the row with its length: a balance of 16 bytes, a nonce of 8, waiting fees of 16
    // and a cancel count of 4.
    expected.push(0);
    expected.extend_from_slice(&[0xa1; 32]);
    expected.push(1);
    expected.extend_from_slice(&[44, 0, 0, 0]);
    expected.extend_from_slice(&0x0102_u128.to_le_bytes());
    expected.extend_from_slice(&3_u64.to_le_bytes());
    expected.extend_from_slice(&0_u128.to_le_bytes());
    expected.extend_from_slice(&0_u32.to_le_bytes());
    // The second: the same table, the address, and the mark of an absent row with no value.
    expected.push(0);
    expected.extend_from_slice(&[0xa2; 32]);
    expected.push(0);
    assert_eq!(encode_block_undo(&undo), expected);
    // The helpers of the tests below build the same bytes.
    assert_eq!(
        block_undo_bytes(&[
            present_entry(0xa1, &encode_account(&account(0x0102, 3))),
            absent_entry(0xa2),
        ]),
        expected
    );
}

#[test]
fn a_truncated_block_undo_is_refused() {
    let bytes = encode_block_undo(&sample_block_undo());
    for len in 0..bytes.len() {
        assert!(
            matches!(
                decode_whole_block_undo(&bytes[..len]),
                Err(BlockUndoDecodeError::Encoding(
                    DecodeError::UnexpectedEnd { .. }
                ))
            ),
            "a prefix of {len} bytes: {:?}",
            decode_whole_block_undo(&bytes[..len])
        );
    }
}

#[test]
fn a_block_undo_entry_of_an_unknown_table_is_refused() {
    for tag in [5, u8::MAX] {
        assert_eq!(
            decode_whole_block_undo(&block_undo_bytes(&[
                absent_entry(4),
                absent_entry_of(tag, 5)
            ])),
            Err(BlockUndoDecodeError::Encoding(DecodeError::UnknownTag {
                type_name: "state table",
                tag,
            }))
        );
    }
}

#[test]
fn a_block_undo_entry_with_an_unknown_presence_mark_is_refused() {
    let mut entry = absent_entry(5);
    *entry.last_mut().unwrap() = 2;
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[entry])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnknownTag {
            type_name: "undo entry presence",
            tag: 2,
        }))
    );
}

#[test]
fn block_undo_entries_out_of_key_order_are_refused() {
    let row = encode_account(&account(1, 0));
    // In order, the entries decode.
    assert!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry(1),
            present_entry(2, &row),
            absent_entry(3),
        ]))
        .is_ok()
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry(1),
            absent_entry(3),
            present_entry(2, &row),
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 2 })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            present_entry(2, &row),
            absent_entry(1)
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 1 })
    );
}

#[test]
fn a_repeated_block_undo_entry_is_refused() {
    let row = encode_account(&account(1, 0));
    // The same key twice, with the same value or with another.
    for second in [absent_entry(2), present_entry(2, &row)] {
        assert_eq!(
            decode_whole_block_undo(&block_undo_bytes(&[
                absent_entry(1),
                absent_entry(2),
                second
            ])),
            Err(BlockUndoDecodeError::RepeatedEntry { index: 2 })
        );
    }
}

#[test]
fn a_block_undo_entry_marked_present_with_the_empty_record_is_refused() {
    // The empty record has one encoding in an undo record: the absent mark.
    let empty_row = encode_account(&AccountRecord::default());
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry(1),
            present_entry(2, &empty_row),
        ])),
        Err(BlockUndoDecodeError::AbsentValueMarkedPresent { index: 1 })
    );
}

#[test]
fn a_block_undo_entry_whose_row_is_longer_than_its_record_or_malformed_is_refused() {
    // An account row ends at the time its alert was raised.
    let mut long_row = encode_account(&account(1, 0));
    long_row.push(0);
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_entry(1, &long_row)])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::TrailingBytes {
            num_bytes: 1
        }))
    );
    // A row cut short inside the entry, with the next entry's bytes after it.
    let short_row = &encode_account(&account(1, 0))[..23];
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            present_entry(1, short_row),
            absent_entry(2)
        ])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        }))
    );
    // Bytes after the last entry are left to the caller, which refuses them.
    let mut trailing = block_undo_bytes(&[absent_entry(1)]);
    trailing.push(0);
    let mut reader = Reader::new(&trailing);
    assert!(decode_block_undo(&mut reader).is_ok());
    assert_eq!(reader.remaining_len(), 1);
}

#[test]
fn a_block_undo_count_above_the_entries_is_refused_before_anything_is_allocated() {
    let mut bytes = u32::MAX.to_le_bytes().to_vec();
    bytes.extend_from_slice(&absent_entry(1));
    assert_eq!(
        decode_whole_block_undo(&bytes),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        }))
    );
}

#[test]
fn each_block_undo_error_says_what_is_wrong() {
    assert_eq!(
        BlockUndoDecodeError::OutOfKeyOrder { index: 2 }.to_string(),
        "undo entry 2 is out of key order"
    );
    assert_eq!(
        BlockUndoDecodeError::RepeatedEntry { index: 3 }.to_string(),
        "undo entry 3 repeats the key before it"
    );
    assert_eq!(
        BlockUndoDecodeError::AbsentValueMarkedPresent { index: 4 }.to_string(),
        "undo entry 4 is marked present with the value of an absent row"
    );
    assert_eq!(
        BlockUndoDecodeError::from(DecodeError::UnknownTag {
            type_name: "state table",
            tag: 9
        })
        .to_string(),
        "unknown state table tag 9"
    );
}

/// An account record that is not the empty one.
fn generated_record() -> impl proptest::strategy::Strategy<Value = AccountRecord> {
    (any::<u128>(), any::<u64>(), any::<u128>(), any::<u32>())
        .prop_map(
            |(balance, nonce, waiting_fees, cancel_count)| AccountRecord {
                waiting_fees: Amount(waiting_fees),
                cancel_count: CancelCount(cancel_count),
                ..account(balance, nonce)
            },
        )
        .prop_filter("the empty record is the absent row", |record| {
            *record != AccountRecord::default()
        })
}

/// Distinct keys in order across all five state tables, including watcher rows for codec coverage.
fn generated_block_undo() -> impl proptest::strategy::Strategy<Value = BlockUndo> {
    (
        proptest::collection::btree_map(
            any::<[u8; 32]>(),
            proptest::option::of(generated_record()),
            0..5,
        ),
        proptest::collection::btree_map(
            any::<[u8; 32]>(),
            proptest::option::of(generated_account_policy_state()),
            0..4,
        ),
        proptest::collection::btree_map(
            generated_queue_key(),
            proptest::option::of(generated_queued_transfer()),
            0..4,
        ),
        // No entry of the counter, one that was absent, which is 0, or one of any value.
        proptest::option::of(prop_oneof![1 => Just(0_u64), 3 => any::<u64>()]),
        proptest::collection::btree_map(any::<[u8; 32]>(), generated_watcher(), 0..4),
    )
        .prop_map(
            |(
                accounts,
                account_policy_states,
                queued_transfers,
                next_sequence_number,
                watchers,
            )| {
                BlockUndo {
                    rows_before: accounts
                        .into_iter()
                        .map(|(address, record)| {
                            StateRow::Account(Address(Digest(address)), record.unwrap_or_default())
                        })
                        .chain(
                            account_policy_states
                                .into_iter()
                                .map(|(address, policy_state)| {
                                    StateRow::AccountPolicyState(
                                        Address(Digest(address)),
                                        policy_state,
                                    )
                                }),
                        )
                        .chain(queued_transfers.into_iter().map(|(key, delayed_transfer)| {
                            StateRow::DelayedTransfer(key, delayed_transfer)
                        }))
                        .chain(next_sequence_number.map(StateRow::DelayedSequence))
                        .chain(watchers.into_iter().map(|(address, watcher)| {
                            StateRow::Watcher(Address(Digest(address)), watcher)
                        }))
                        .collect(),
                }
            },
        )
}

proptest::proptest! {
    /// Round trip: an undo record decodes back from its encoding, with nothing left over.
    #[test]
    fn any_block_undo_round_trips(undo in generated_block_undo()) {
        let bytes = encode_block_undo(&undo);
        proptest::prop_assert_eq!(decode_whole_block_undo(&bytes), Ok(undo));
    }

    /// Canonical: any byte string is refused, or is the encoding of the record it decodes
    /// to. Mutating valid encodings exercises the row decoders past the entry count.
    #[test]
    fn any_bytes_are_refused_or_are_the_encoding_of_what_they_decode_to(
        undo in generated_block_undo(),
        changes in proptest::collection::vec(
            (proptest::prelude::any::<proptest::sample::Index>(), proptest::prelude::any::<u8>()),
            0..4,
        ),
        num_bytes_cut in 0usize..3,
        added in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..3),
    ) {
        let mut bytes = encode_block_undo(&undo);
        for (index, byte) in changes {
            let index = index.index(bytes.len());
            bytes[index] = byte;
        }
        bytes.truncate(bytes.len().saturating_sub(num_bytes_cut));
        bytes.extend_from_slice(&added);
        if let Ok(decoded) = decode_whole_block_undo(&bytes) {
            proptest::prop_assert_eq!(encode_block_undo(&decoded), bytes);
            // What decodes is in key order with no key twice.
            let keys: Vec<_> = decoded.rows_before.iter().map(StateRow::key).collect();
            proptest::prop_assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }
}

#[test]
fn a_block_undo_holds_rows_of_the_account_policy_states_table_under_its_own_tag() {
    let policy_state = account_policy_state(1);
    let undo = BlockUndo {
        rows_before: vec![
            StateRow::AccountPolicyState(Address(Digest([0xd1; 32])), Some(policy_state.clone())),
            StateRow::AccountPolicyState(Address(Digest([0xd2; 32])), None),
        ],
    };
    // A complete stored policy and the pending proposal.
    let expected = block_undo_bytes(&[
        present_entry_of(ACCOUNT_POLICY_STATES, 0xd1, &policy_state.encode()),
        absent_entry_of(ACCOUNT_POLICY_STATES, 0xd2),
    ]);
    assert_eq!(encode_block_undo(&undo), expected);
    assert_eq!(expected[4], 1);
    assert_eq!(decode_whole_block_undo(&expected), Ok(undo));
}

#[test]
fn a_block_undo_entry_whose_account_policy_state_is_malformed_is_refused() {
    let entry_error = |row: &[u8]| {
        decode_whole_block_undo(&block_undo_bytes(&[present_entry_of(
            ACCOUNT_POLICY_STATES,
            1,
            row,
        )]))
    };
    let row = account_policy_state(1).encode();
    let mut oversized = row.clone();
    oversized[0] = 13;
    assert_eq!(
        entry_error(&oversized),
        Err(BlockUndoDecodeError::Encoding(DecodeError::LengthOverCap {
            type_name: "AccountPolicy.keys",
            len: 13,
            cap: 12
        }))
    );
    let mut reader = Reader::new(&row);
    starknet_pq_ledger_core::AccountPolicy::decode_from(&mut reader).unwrap();
    let pending_start = row.len() - reader.remaining_len();
    assert_eq!(
        entry_error(&row[..pending_start]),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0
        }))
    );
    let mut unknown_pending = row;
    unknown_pending[pending_start] = 2;
    assert_eq!(
        entry_error(&unknown_pending),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnknownTag {
            type_name: "AccountPolicyState.pending",
            tag: 2
        }))
    );
}

#[test]
fn block_undo_entries_order_by_table_before_key() {
    // The same 32 bytes are two keys, one per table read by address, in the order of the
    // tables; the queue and its counter come after them.
    let in_order = [
        absent_entry_of(ACCOUNTS, 9),
        absent_entry_of(ACCOUNT_POLICY_STATES, 9),
        absent_queue_entry(9, 9),
        absent_sequence_entry(),
    ];
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&in_order)),
        Ok(BlockUndo {
            rows_before: vec![
                StateRow::Account(Address(Digest([9; 32])), AccountRecord::default()),
                StateRow::AccountPolicyState(Address(Digest([9; 32])), None),
                StateRow::DelayedTransfer(queue_key(9, 9), None),
                StateRow::DelayedSequence(0),
            ],
        })
    );
    // A lower key in a later table is in order; a later table before an earlier one is not.
    assert!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry_of(ACCOUNTS, 9),
            absent_entry_of(ACCOUNT_POLICY_STATES, 1),
            absent_queue_entry(0, 0),
        ]))
        .is_ok()
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry_of(ACCOUNT_POLICY_STATES, 1),
            absent_entry_of(ACCOUNTS, 9),
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 1 })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_entry_of(ACCOUNT_POLICY_STATES, 9),
            present_entry_of(ACCOUNT_POLICY_STATES, 9, &account_policy_state(1).encode()),
        ])),
        Err(BlockUndoDecodeError::RepeatedEntry { index: 1 })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_queue_entry(0, 0),
            absent_entry_of(ACCOUNT_POLICY_STATES, 9),
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 1 })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_sequence_entry(),
            absent_queue_entry(u64::MAX, u64::MAX),
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 1 })
    );
}

#[test]
fn test_a_block_undo_holds_rows_of_the_queue_and_its_counter_under_their_own_tags() {
    let queued = queued_transfer(1);
    let undo = BlockUndo {
        rows_before: vec![
            StateRow::DelayedTransfer(queue_key(0x0102, 3), Some(queued.clone())),
            StateRow::DelayedTransfer(queue_key(0x0102, 4), None),
            StateRow::DelayedSequence(0x0a0b),
        ],
    };
    let mut expected = vec![3, 0, 0, 0];
    // The first entry: the `delayed_transfers` table, the key of 16 bytes (the release time
    // then the sequence number, each big-endian), the mark of a row that existed, and the
    // row with its length.
    expected.push(2);
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 3]);
    expected.push(1);
    expected.extend_from_slice(&[142, 0, 0, 0]);
    expected.extend_from_slice(&queued.encode());
    // The second: the same table, the key, and the mark of an absent row with no value.
    expected.push(2);
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
    expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 4]);
    expected.push(0);
    // The third: the `delayed_meta` table, no key, the mark of a row that existed, and the
    // next sequence number as the table holds it, 8 bytes little-endian.
    expected.push(3);
    expected.push(1);
    expected.extend_from_slice(&[8, 0, 0, 0]);
    expected.extend_from_slice(&[0x0b, 0x0a, 0, 0, 0, 0, 0, 0]);
    assert_eq!(encode_block_undo(&undo), expected);
    assert_eq!(decode_whole_block_undo(&expected), Ok(undo));

    // The counter that was absent is 0, under the absent mark.
    let counter_absent = BlockUndo {
        rows_before: vec![StateRow::DelayedSequence(0)],
    };
    assert_eq!(encode_block_undo(&counter_absent), [1, 0, 0, 0, 3, 0]);
    assert_eq!(
        decode_whole_block_undo(&[1, 0, 0, 0, 3, 0]),
        Ok(counter_absent)
    );
}

#[test]
fn test_block_undo_entries_of_the_queue_order_as_their_keys_do() {
    // By release time before sequence number: the greatest sequence number of one second is
    // below the least of the next.
    let in_order = [
        absent_queue_entry(0, 0),
        absent_queue_entry(0, u64::MAX),
        absent_queue_entry(1, 0),
        absent_queue_entry(u64::MAX, u64::MAX),
    ];
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&in_order)),
        Ok(BlockUndo {
            rows_before: vec![
                StateRow::DelayedTransfer(queue_key(0, 0), None),
                StateRow::DelayedTransfer(queue_key(0, u64::MAX), None),
                StateRow::DelayedTransfer(queue_key(1, 0), None),
                StateRow::DelayedTransfer(queue_key(u64::MAX, u64::MAX), None),
            ],
        })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_queue_entry(1, 0),
            absent_queue_entry(0, u64::MAX),
        ])),
        Err(BlockUndoDecodeError::OutOfKeyOrder { index: 1 })
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_queue_entry(120, 7),
            present_queue_entry(120, 7, &queued_transfer(1).encode()),
        ])),
        Err(BlockUndoDecodeError::RepeatedEntry { index: 1 })
    );
    // The counter has one row, so a second entry of it repeats the first.
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[
            absent_sequence_entry(),
            present_sequence_entry(&7_u64.to_le_bytes()),
        ])),
        Err(BlockUndoDecodeError::RepeatedEntry { index: 1 })
    );
}

#[test]
fn test_a_block_undo_entry_whose_queue_row_or_counter_is_malformed_is_refused() {
    let row = queued_transfer(1).encode();
    // The number of records paid for follows the request, the sender, the time, the cancel count
    // and the fee: with one transfer, two records are one too many.
    let num_records_at = 32 + 32 + 8 + 4 + 16;
    let mut more_records_than_transfers = row.clone();
    assert_eq!(more_records_than_transfers[num_records_at], 1);
    more_records_than_transfers[num_records_at] = 2;
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_queue_entry(
            120,
            0,
            &more_records_than_transfers
        )])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::Invalid {
            type_name: "DelayedTransfer",
            reason: "more records paid for than transfers",
        }))
    );
    let mut long_row = row.clone();
    long_row.push(0);
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_queue_entry(120, 0, &long_row)])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::TrailingBytes {
            num_bytes: 1
        }))
    );
    // Every cut of an entry is refused: within the key, at the mark, within the row.
    let entry = present_queue_entry(120, 0, &row);
    for num_bytes in 0..entry.len() {
        let result = decode_whole_block_undo(&block_undo_bytes(&[entry[..num_bytes].to_vec()]));
        assert!(
            matches!(
                result,
                Err(BlockUndoDecodeError::Encoding(
                    DecodeError::UnexpectedEnd { .. }
                ))
            ),
            "{num_bytes} bytes of the entry: {result:?}"
        );
    }

    // The counter is 8 bytes: 7 end early and 9 leave one over.
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_sequence_entry(&[1; 7])])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::UnexpectedEnd {
            needed: 8,
            remaining: 7
        }))
    );
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_sequence_entry(&[1; 9])])),
        Err(BlockUndoDecodeError::Encoding(DecodeError::TrailingBytes {
            num_bytes: 1
        }))
    );
    // The counter at 0 has one encoding in an undo record: the absent mark.
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_sequence_entry(&[0; 8])])),
        Err(BlockUndoDecodeError::AbsentValueMarkedPresent { index: 0 })
    );
    // The largest counter is a row like any other.
    assert_eq!(
        decode_whole_block_undo(&block_undo_bytes(&[present_sequence_entry(&[0xff; 8])])),
        Ok(BlockUndo {
            rows_before: vec![StateRow::DelayedSequence(u64::MAX)],
        })
    );
}

#[test]
fn score_keys_keep_the_two_address_families_apart() {
    let v4: IpAddr = "10.0.0.1".parse().unwrap();
    let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
    assert_ne!(score_key(v4), score_key(mapped));
    assert_eq!(score_key(v4).parse::<IpAddr>(), Ok(v4));
    assert_eq!(score_key(mapped).parse::<IpAddr>(), Ok(mapped));
}

#[test]
fn test_watcher_undo_rejects_an_oversized_history_before_reading_raises() {
    let bytes = block_undo_bytes(&[present_entry_of(WATCHER_HISTORY, 1, &[0, 176])]);
    assert_eq!(
        decode_whole_block_undo(&bytes),
        Err(BlockUndoDecodeError::Encoding(DecodeError::LengthOverCap {
            type_name: "WatcherHistory",
            len: 176,
            cap: 175,
        }))
    );
}

#[test]
fn test_watcher_undo_keeps_a_cleared_history_and_distinguishes_an_absent_row() {
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 1).unwrap();
    watcher.transition(Delay::Zero, 7_201).unwrap();
    let undo = BlockUndo {
        rows_before: vec![
            StateRow::Watcher(Address::from([1; 32]), watcher),
            StateRow::Watcher(Address::from([2; 32]), WatcherState::default()),
        ],
    };
    // No current alert, one raise at timestamp 1 with level 3.
    let bytes = block_undo_bytes(&[
        present_entry_of(WATCHER_HISTORY, 1, &[0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 3]),
        absent_entry_of(WATCHER_HISTORY, 2),
    ]);
    assert_eq!(encode_block_undo(&undo), bytes);
    assert_eq!(decode_whole_block_undo(&bytes), Ok(undo));
    let empty = block_undo_bytes(&[present_entry_of(WATCHER_HISTORY, 1, &[0, 0])]);
    assert_eq!(
        decode_whole_block_undo(&empty),
        Err(BlockUndoDecodeError::AbsentValueMarkedPresent { index: 0 })
    );
}

#[test]
fn prune_floors_are_three_heights_the_undo_records_first() {
    let floors = PruneFloors {
        undo: Height(0x0102),
        bodies: Height(3),
        bodies_end: Height(u64::MAX),
    };
    let row = encode_prune_floors(floors);
    assert_eq!(
        row,
        [
            [0x02, 0x01, 0, 0, 0, 0, 0, 0],
            [3, 0, 0, 0, 0, 0, 0, 0],
            [0xff; 8]
        ]
        .concat()
    );
    assert_eq!(decode_prune_floors(&mut Reader::new(&row)), Ok(floors));
}

#[test]
fn rejects_truncated_prune_floors() {
    let row = encode_prune_floors(PruneFloors::default());
    for num_bytes in 0..row.len() {
        assert!(
            matches!(
                decode_prune_floors(&mut Reader::new(&row[..num_bytes])),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "{num_bytes} bytes"
        );
    }
}

proptest! {
    /// Round trip: any floors decode from their row, which the decoding reads whole.
    #[test]
    fn any_prune_floors_round_trip(
        undo in any::<u64>(),
        bodies in any::<u64>(),
        bodies_end in any::<u64>(),
    ) {
        let floors = PruneFloors {
            undo: Height(undo),
            bodies: Height(bodies),
            bodies_end: Height(bodies_end),
        };
        let row = encode_prune_floors(floors);
        let mut reader = Reader::new(&row);
        prop_assert_eq!(decode_prune_floors(&mut reader), Ok(floors));
        prop_assert_eq!(reader.remaining_len(), 0);
    }
}

/// The list entry of the transaction whose hash is `hash_byte` in every byte, signed by the
/// owner key that is `owner_key` in every byte and, with `guardian_key`, by that guardian key.
fn list_entry(hash_byte: u8, owner_key: u8, guardian_key: Option<u8>) -> TxListEntry {
    let key = |byte| PublicKey::new(SignatureScheme::SlhBlake2s128s, &[byte; 32]).unwrap();
    TxListEntry {
        tx_hash: TxHash::from([hash_byte; 32]),
        keys: RoleLists::from_single_signers(Some(key(owner_key)), guardian_key.map(key)),
    }
}

#[test]
fn a_prune_leftover_is_the_block_the_first_position_and_the_entries_left() {
    let entries = [list_entry(0xa1, 6, None), list_entry(0xa2, 7, Some(8))];
    let leftover = PruneLeftover {
        block_hash: BlockHash::from([0xb1; 32]),
        first_position: 0x0102,
        listed: entries.to_vec(),
    };
    let row = encode_prune_leftover(&leftover);
    // Each entry as a block's list holds one: its hash, then its keys.
    let [owner_only, co_signed] = entries.each_ref().map(Encode::encode);
    assert_eq!(owner_only[..32], [0xa1; 32]);
    assert_eq!(co_signed[..32], [0xa2; 32]);
    assert_eq!(
        row,
        [
            [0xb1; 32].as_slice(),
            [0x02, 0x01, 0, 0].as_slice(),
            [2, 0, 0, 0].as_slice(),
            owner_only.as_slice(),
            co_signed.as_slice(),
        ]
        .concat()
    );
    assert_eq!(decode_prune_leftover(&mut Reader::new(&row)), Ok(leftover));
}

#[test]
fn rejects_a_truncated_prune_leftover() {
    let row = encode_prune_leftover(&PruneLeftover {
        block_hash: BlockHash::from([0xb1; 32]),
        first_position: 7,
        listed: vec![list_entry(0xa1, 6, Some(8))],
    });
    for num_bytes in 0..row.len() {
        assert!(
            matches!(
                decode_prune_leftover(&mut Reader::new(&row[..num_bytes])),
                Err(DecodeError::UnexpectedEnd { .. })
            ),
            "{num_bytes} bytes"
        );
    }
}

proptest! {
    /// Round trip: any leftover decodes from its row, which the decoding reads whole.
    #[test]
    fn any_prune_leftover_round_trips(
        block_hash in any::<[u8; 32]>(),
        first_position in any::<u32>(),
        listed in proptest::collection::vec(
            (any::<u8>(), any::<u8>(), proptest::option::of(any::<u8>())),
            0..8,
        ),
    ) {
        let leftover = PruneLeftover {
            block_hash: BlockHash::from(block_hash),
            first_position,
            listed: listed
                .into_iter()
                .map(|(hash_byte, owner_key, guardian_key)| {
                    list_entry(hash_byte, owner_key, guardian_key)
                })
                .collect(),
        };
        let row = encode_prune_leftover(&leftover);
        let mut reader = Reader::new(&row);
        prop_assert_eq!(decode_prune_leftover(&mut reader), Ok(leftover));
        prop_assert_eq!(reader.remaining_len(), 0);
    }
}

fn finality_state(num_pending_pins: u8, lock_reason: Option<LockReason>) -> FinalityState {
    let first_locked = lock_reason.map(|reason| FirstLock {
        block: BlockHash::from([3; 32]),
        reason,
    });
    FinalityState {
        decided: BlockHash::from([1; 32]),
        last_final: BlockHash::from([2; 32]),
        first_locked,
        pending_pins: (0..num_pending_pins)
            .map(|index| PendingPin {
                root: BlockHash::from([10 + index; 32]),
                pinned: BlockHash::from([20 + index; 32]),
                start_secs: 0x0102_0304_0506_0708 + u64::from(index),
            })
            .collect(),
        halted_start_secs: None,
    }
}

#[test]
fn a_finality_state_round_trips_with_and_without_a_locked_block_a_halt_and_pending_pins() {
    let candidate = BlockHash::from([4; 32]);
    let rival = BlockHash::from([5; 32]);
    let halted = |state: FinalityState| FinalityState {
        halted_start_secs: Some(0x1112_1314_1516_1718),
        ..state
    };
    for state in [
        halted(finality_state(0, None)),
        halted(finality_state(2, Some(LockReason::RivalWork { rival }))),
        finality_state(0, None),
        finality_state(0, Some(LockReason::PinnedIsNotCandidate { candidate })),
        finality_state(0, Some(LockReason::NoValidatedCandidate)),
        finality_state(1, None),
        finality_state(3, Some(LockReason::RivalWork { rival })),
        finality_state(3, Some(LockReason::SyncedRivalWork)),
    ] {
        let bytes = encode_finality_state(&state);
        let mut reader = Reader::new(&bytes);
        assert_eq!(decode_finality_state(&mut reader), Ok(state));
        assert_eq!(reader.remaining_len(), 0);
    }
}

#[test]
fn a_finality_state_cut_short_or_with_an_unknown_mark_is_refused() {
    let bytes = encode_finality_state(&finality_state(2, None));
    // Cut inside the fixed part, and inside the second pending pin.
    for length in [0, 63, 64, 65, bytes.len() - 1] {
        assert!(decode_finality_state(&mut Reader::new(&bytes[..length])).is_err());
    }
    let mut marked = bytes;
    marked[64] = 2;
    assert_eq!(
        decode_finality_state(&mut Reader::new(&marked)),
        Err(DecodeError::UnknownTag {
            type_name: "first locked block",
            tag: 2
        })
    );
    // The reason follows the locked block: one past the last reason is refused, and a
    // reason that names a block is refused without it.
    let locked = encode_finality_state(&finality_state(0, Some(LockReason::SyncedRivalWork)));
    assert_eq!(locked[97], 3);
    let mut unknown_reason = locked.clone();
    unknown_reason[97] = 4;
    assert_eq!(
        decode_finality_state(&mut Reader::new(&unknown_reason)),
        Err(DecodeError::UnknownTag {
            type_name: "lock reason",
            tag: 4
        })
    );
    let mut reason_without_block = locked;
    reason_without_block[97] = 2;
    // Only the mark of the halt is left where the rival's hash is read.
    assert_eq!(
        decode_finality_state(&mut Reader::new(&reason_without_block)),
        Err(DecodeError::UnexpectedEnd {
            needed: 32,
            remaining: 1
        })
    );
    // The mark of a halt follows that of an absent locked block.
    marked[64] = 0;
    marked[65] = 2;
    assert_eq!(
        decode_finality_state(&mut Reader::new(&marked)),
        Err(DecodeError::UnknownTag {
            type_name: "halted window start",
            tag: 2
        })
    );
}
