use std::collections::HashSet;

use proptest::prelude::*;
use redb::{DatabaseError, Key, ReadableMultimapTable, StorageError, TableHandle, Value};
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_ledger_core::transaction::{Transfer, Transfers};
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Amount, Authorization, BLOCK_GAS_LIMIT, ChainId, Delay, DelayParams,
    Digest, FeeParams, GasAmount, GasPrice, Nonce, PublicKey, RoleLists, SchemeSet, Signature,
    SignatureScheme, TransactionVersion, TripletIndex,
};
use starknet_pq_p2p::authorization_record::{AuthorizationRecord, KeyBits, SignerKeys};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::chain::{ChainIndex, ChainRecoveryError};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::config::{GenesisParams, NodeConfig};
use starknet_pq_p2p::executor::{Executor, SignedBody, StateFailure};
use starknet_pq_p2p::message::{Handshake, Message, TxsReply};
use starknet_pq_p2p::node::{Action as NodeAction, Node};
use starknet_pq_p2p::peer::Direction;
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::proven_range::ProvenRange;
use starknet_pq_p2p::pruning::{PruneBatchTxs, prune_plan};
use starknet_pq_p2p::release_outcome::{ReleaseEffect, ReleaseListEntry};
use starknet_pq_p2p::retention::Retention;
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{BlockStatus, BlockTx, MemoryStorage};
use starknet_pq_p2p::transfer_status::{TransferEffect, TransferStatusEntry};
use starknet_pq_p2p::tx_execution::{ExecutionParams, Signers};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::units::{ConnectionNonce, PeerId, ProtocolVersion};
use starknet_pq_p2p::upgrades::{Upgrade, Upgrades};
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;
use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::{
    TableRows, TestStorage, every_row, on_every_engine, open,
};
use crate::generated_state_rows::{
    GENERATED_KEY_PARTS, account_policy_state, configured, generated_account_policy_state,
    generated_queue_key, generated_queued_transfer, generated_watcher, queue_key, queued_transfer,
};

// The tests that hold for a storage on disk whatever its engine. The others are redb's own.
on_every_engine! {
    the_proven_chain_reads_back_as_from_the_memory_storage_and_outlives_a_reopen,
    a_new_database_is_empty,
    test_block_bodies_read_effects_by_inclusion_and_keep_missing_slots,
    every_write_reads_back_as_from_the_memory_storage,
    transactions_read_in_one_go_are_those_read_one_by_one_in_order,
    test_a_node_serves_both_listed_copies_across_a_chain_switch_and_reopen,
    test_forks_listing_the_same_keys_share_one_body_and_the_first_authorization,
    test_a_mark_replaces_only_its_listed_signatures,
    #[should_panic(expected = "a block must supply each body and entry it does not reuse")]
    test_an_existing_body_cannot_supply_a_missing_entry,
    #[should_panic(expected = "a stored entry has its body")]
    test_even_a_proven_entry_requires_a_stored_body,
    recovery_rejects_a_missing_height_and_a_mismatched_head,
    a_reopened_database_holds_every_write,
    a_write_is_applied_in_order,
    an_aux_pow_is_stored_with_its_block_and_outlives_a_reopen,
    a_database_stays_bound_to_the_network_params_it_was_first_given,
    test_all_stored_forks_keep_their_listed_entries,
    any_writes_of_state_rows_and_undo_records_read_back_as_from_the_memory_storage,
    blocks_applied_then_reverted_leave_the_accounts_table_byte_for_byte_as_it_was,
    test_watcher_undo_restores_a_full_history_after_pruning_and_reopen,
    prune_floors_start_at_height_one_and_the_last_written_outlive_a_reopen,
    the_prune_leftover_is_absent_until_written_and_the_last_written_outlives_a_reopen,
    a_pruned_block_reads_as_absent_and_what_another_block_lists_stays,
    pruning_rows_that_are_not_there_changes_nothing,
    a_block_pruned_in_two_pieces_reads_as_one_pruned_whole,
    a_plan_over_a_thousand_transactions_prunes_them_on_disk,
    the_durations_of_the_writes_that_connect_a_block_are_counted_and_of_no_other,
}

impl TestStorage for RedbStorage {
    fn table_rows(&self, table: &str) -> TableRows {
        let read = self.database.begin_read().unwrap();
        match table {
            table_names::TXS | table_names::TRANSFER_STATUS => {
                rows_of::<&[u8; 64], &[u8]>(&read, table)
            }
            table_names::MAIN_CHAIN => rows_of::<u64, HashKey>(&read, table),
            table_names::CHECKPOINTS => rows_of::<u64, &[u8]>(&read, table),
            table_names::DELAYED_TRANSFERS => {
                rows_of::<&[u8; DELAYED_TRANSFER_KEY_BYTES], &[u8]>(&read, table)
            }
            table_names::CHAIN_META => rows_of::<&str, &[u8]>(&read, table),
            table_names::DELAYED_META => rows_of::<&str, u64>(&read, table),
            table_names::PEER_SCORES => rows_of::<&str, u8>(&read, table),
            table_names::TX_BLOCKS => {
                let table = read.open_multimap_table(TX_BLOCKS).unwrap();
                let mut rows = TableRows::new();
                for row in table.iter().unwrap() {
                    let (tx_hash, blocks) = row.unwrap();
                    for block in blocks {
                        let block = block.unwrap();
                        let (block_hash, position) = block.value();
                        let position = position.to_be_bytes();
                        let key = [tx_hash.value().as_slice(), block_hash, &position].concat();
                        rows.push((key, Vec::new()));
                    }
                }
                rows
            }
            _ => rows_of::<HashKey, &[u8]>(&read, table),
        }
    }

    fn remove_row(&mut self, table: &str, key: &[u8]) {
        let write = self.database.begin_write().unwrap();
        if table == MAIN_CHAIN.name() {
            let height = u64::from_be_bytes(key.try_into().unwrap());
            write
                .open_table(MAIN_CHAIN)
                .unwrap()
                .remove(height)
                .unwrap();
        } else {
            let table: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table);
            let key: &[u8; 32] = key.try_into().unwrap();
            write.open_table(table).unwrap().remove(key).unwrap();
        }
        write.commit().unwrap();
    }
}

/// The rows of a table whose keys are `K` and values `V`.
fn rows_of<K: Key + 'static, V: Value + 'static>(read: &ReadTransaction, table: &str) -> TableRows {
    read.open_table(TableDefinition::<K, V>::new(table))
        .unwrap()
        .iter()
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (
                big_endian::<K>(&key.value()),
                big_endian::<V>(&value.value()),
            )
        })
        .collect()
}

/// The bytes redb stores for `value`, but those of a number in big-endian order.
fn big_endian<T: Value>(value: &T::SelfType<'_>) -> Vec<u8> {
    let mut bytes = T::as_bytes(value).as_ref().to_vec();
    if T::type_name() == u64::type_name() {
        bytes.reverse();
    }
    bytes
}

/// A key of the test scheme's length that no seed gives: `sender` in every byte.
fn public_key(sender: u8) -> PublicKey {
    let scheme = SignatureScheme::SlhBlake2s128s;
    PublicKey::new(scheme, &vec![sender; scheme.public_key_bytes()])
        .expect("the scheme's key length")
}

fn sender_address(sender: u8) -> Address {
    public_key(sender).address()
}

pub(crate) fn listed_entry(transaction: &Transaction) -> TxListEntry {
    TxListEntry::of_transaction(transaction, ChainId::DEVNET)
}

pub(crate) fn signed_tx(transaction: Transaction) -> BlockTx {
    BlockTx::Signed {
        tx_hash: transaction.tx_hash(ChainId::DEVNET),
        transaction,
    }
}

/// A payment of account `sender` at `nonce`.
/// Storage writes a transaction and reads it back and never verifies one, so its key and
/// signature are bytes of the scheme's lengths that no key signed: `sender` repeated for the
/// key, and the nonce's low byte for the signature.
pub(crate) fn transaction(sender: u8, nonce: u64) -> Transaction {
    let scheme = SignatureScheme::SlhBlake2s128s;
    let signature = Signature::new(
        scheme,
        &vec![nonce.to_le_bytes()[0]; scheme.signature_bytes()],
    )
    .expect("the scheme's signature length");
    let body = TxBody {
        version: TransactionVersion::V1,

        sender: sender_address(sender),
        nonce: Nonce(nonce),
        price: GasPrice(3),
        action: Action::Transfer {
            triplet_index: TripletIndex::new(0).unwrap(),
            transfers: Transfers::new(vec![Transfer {
                recipient: Address::from([9; 32]),
                amount: Amount(5),
            }])
            .unwrap(),
        },
        metadata: None,
    };
    Transaction {
        body,
        authorization: RoleLists::from_single_signers(
            Some(Authorization::new(public_key(sender), signature).unwrap()),
            None,
        ),
    }
}

/// A block on `parent_hash`; `salt` tells siblings apart, through the reward address.
pub(crate) fn block(parent_hash: BlockHash, height: u64, salt: u8) -> (BlockHash, StoredHeader) {
    let header = BlockHeader {
        upgrade_id: Upgrade::LAUNCH.id,
        parent_hash,
        height: Height(height),
        tx_list_commitment: Digest::default(),
        release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
        gas_used: GasAmount(0),
        reward_address: Address::from([salt; 32]),
        timestamp: 1_700_000_000,
        difficulty_target: CompactTarget::EASIEST,
    };
    let stored = StoredHeader {
        header,
        height: Height(height),
        total_work: Work::from(u128::from(height) + 1),
        status: BlockStatus::Stored,
    };
    (header.hash(), stored)
}

/// An AuxPoW of `stored`'s block.
fn aux_pow_of(stored: &StoredHeader) -> AuxPow {
    BitcoinJob::new(&stored.header.hash(), 0)
        .unwrap()
        .aux_pow(0)
}

pub(crate) fn store_block(stored: StoredHeader, transactions: Vec<BlockTx>) -> WriteOp {
    WriteOp::PutBlock {
        block_hash: stored.header.hash(),
        stored,
        aux_pow: Some(Box::new(aux_pow_of(&stored))),
        transactions,
    }
}

fn head_of(block_hash: BlockHash, stored: &StoredHeader) -> ChainHead {
    ChainHead {
        hash: block_hash,
        height: stored.height,
        total_work: stored.total_work,
    }
}

fn account(balance: u128, nonce: u64) -> AccountRecord {
    AccountRecord {
        balance: Amount(balance),
        nonce: Nonce(nonce),
        waiting_fees: Amount(0),
    }
}

/// Writes that between them use every op: a chain of two blocks with transactions and their
/// undo records, a side block marked invalid, a reorg of one block, accounts and
/// peer scores, then proof marks and a signed copy.
pub(crate) fn writes() -> Vec<Vec<WriteOp>> {
    let (tx_a, tx_b, tx_c) = (transaction(1, 0), transaction(2, 0), transaction(3, 0));
    let (hash_a, hash_b, hash_c) = (
        tx_a.tx_hash(ChainId::DEVNET),
        tx_b.tx_hash(ChainId::DEVNET),
        tx_c.tx_hash(ChainId::DEVNET),
    );
    let (entry_a, entry_b) = (listed_entry(&tx_a), listed_entry(&tx_b));
    let (genesis_hash, genesis) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let (side_hash, side) = block(genesis_hash, 1, 1);
    let (second_hash, second) = block(first_hash, 2, 0);
    let (address_a, address_b) = (sender_address(1), sender_address(2));
    let mut watcher = WatcherState::default();
    watcher.transition(Delay::TwoHours, 1).unwrap();
    vec![
        vec![
            WriteOp::PutBlock {
                block_hash: genesis_hash,
                stored: genesis,
                aux_pow: None,
                transactions: vec![],
            },
            WriteOp::ConnectHead {
                head: head_of(genesis_hash, &genesis),
            },
            WriteOp::PutStateRow(StateRow::Account(address_a, account(1_000, 0))),
            WriteOp::PutStateRow(StateRow::Account(address_b, account(2_000, 0))),
            // Both accounts set a policy.
            WriteOp::PutStateRow(StateRow::AccountPolicyState(
                address_a,
                Some(account_policy_state(1)),
            )),
            WriteOp::PutStateRow(StateRow::AccountPolicyState(
                address_b,
                Some(account_policy_state(5)),
            )),
            // Three transfers wait in the queue, written out of key order: two of one release
            // time, and one of a later time that took its sequence number before them.
            WriteOp::PutStateRow(StateRow::DelayedTransfer(
                queue_key(120, 2),
                Some(queued_transfer(3)),
            )),
            WriteOp::PutStateRow(StateRow::DelayedTransfer(
                queue_key(180, 0),
                Some(queued_transfer(1)),
            )),
            WriteOp::PutStateRow(StateRow::DelayedTransfer(
                queue_key(120, 1),
                Some(queued_transfer(2)),
            )),
            WriteOp::PutStateRow(StateRow::DelayedSequence(3)),
        ],
        vec![WriteOp::PutTx {
            tx_hash: tx_a.tx_hash(ChainId::DEVNET),
            transaction: tx_a,
        }],
        vec![
            WriteOp::PutTx {
                tx_hash: tx_b.tx_hash(ChainId::DEVNET),
                transaction: tx_b,
            },
            WriteOp::PutScore {
                ip: "10.0.0.1".parse().unwrap(),
                score: 13,
            },
            WriteOp::PutScore {
                ip: "2001:db8::1".parse().unwrap(),
                score: 14,
            },
            WriteOp::PutScore {
                ip: "10.0.0.2".parse().unwrap(),
                score: 15,
            },
        ],
        vec![
            // A score at zero is deleted, and deleting one that is not there changes nothing.
            WriteOp::DeleteScore {
                ip: "10.0.0.2".parse().unwrap(),
            },
            WriteOp::DeleteScore {
                ip: "10.0.0.3".parse().unwrap(),
            },
            store_block(
                first,
                vec![
                    BlockTx::Stored(entry_a.clone()),
                    BlockTx::Stored(entry_b.clone()),
                ],
            ),
            store_block(
                side,
                vec![BlockTx::Stored(entry_b.clone()), signed_tx(tx_c)],
            ),
        ],
        vec![
            WriteOp::ConnectHead {
                head: head_of(first_hash, &first),
            },
            WriteOp::PutStateRow(StateRow::Account(address_a, account(900, 1))),
            // The empty record deletes the row.
            WriteOp::PutStateRow(StateRow::Account(address_b, AccountRecord::default())),
            // The first account's policy changed; the second's is gone, as when the
            // block that set it is undone.
            WriteOp::PutStateRow(StateRow::AccountPolicyState(
                address_a,
                Some(account_policy_state(3)),
            )),
            WriteOp::PutStateRow(StateRow::AccountPolicyState(address_b, None)),
            WriteOp::PutStateRow(StateRow::Watcher(address_a, watcher)),
            // The head of the queue left it, and a transfer that is released last joined.
            WriteOp::PutStateRow(StateRow::DelayedTransfer(queue_key(120, 1), None)),
            WriteOp::PutStateRow(StateRow::DelayedTransfer(
                queue_key(u64::MAX, 3),
                Some(queued_transfer(4)),
            )),
            WriteOp::PutStateRow(StateRow::DelayedSequence(4)),
            WriteOp::PutBlockUndo {
                block_hash: first_hash,
                undo: {
                    // Rows that existed and one the block created, of every state table.
                    let mut rows_before = vec![
                        StateRow::Account(address_a, account(1_000, 0)),
                        StateRow::Account(address_b, account(2_000, 0)),
                        StateRow::Account(Address::from([0xcc; 32]), AccountRecord::default()),
                        StateRow::AccountPolicyState(address_a, Some(account_policy_state(1))),
                        StateRow::AccountPolicyState(address_b, Some(account_policy_state(5))),
                        StateRow::AccountPolicyState(Address::from([0xcc; 32]), None),
                        StateRow::DelayedTransfer(queue_key(120, 1), Some(queued_transfer(2))),
                        StateRow::DelayedTransfer(queue_key(u64::MAX, 3), None),
                        StateRow::DelayedSequence(3),
                    ];
                    rows_before.sort_by_key(StateRow::key);
                    BlockUndo { rows_before }
                },
            },
            // The keys that signed the first block's transactions: these stay.
            WriteOp::PutBlockSignerKeys {
                block_hash: first_hash,
                signer_keys: vec![signer_keys(0b1, 0), signer_keys(0b1000_0001, 0b110)],
            },
            // Preserve every local effect, including the new deadline.
            WriteOp::PutBlockReleases {
                block_hash: first_hash,
                releases: vec![
                    release(hash_a, ReleaseEffect::Released),
                    release(
                        hash_b,
                        ReleaseEffect::Rescheduled {
                            release_time: u64::MAX,
                        },
                    ),
                    release(hash_c, ReleaseEffect::DroppedCanceled),
                    release(hash_a, ReleaseEffect::DroppedInsufficientFunds),
                ],
            },
            // The first block's entries in the status index: a request, and an examination of
            // each effect. These stay too.
            WriteOp::PutTransferStatus {
                tx_hash: hash_a,
                block_hash: first_hash,
                entry: TransferStatusEntry::Requested {
                    release_time: u64::MAX,
                },
            },
            WriteOp::PutTransferStatus {
                tx_hash: hash_b,
                block_hash: first_hash,
                entry: TransferStatusEntry::Examined(ReleaseEffect::Rescheduled {
                    release_time: u64::MAX,
                }),
            },
            WriteOp::PutTransferStatus {
                tx_hash: hash_c,
                block_hash: first_hash,
                entry: TransferStatusEntry::Examined(ReleaseEffect::DroppedCanceled),
            },
            WriteOp::PutTransferStatus {
                tx_hash: hash_c,
                block_hash: side_hash,
                entry: TransferStatusEntry::Examined(ReleaseEffect::DroppedInsufficientFunds),
            },
        ],
        vec![
            store_block(second, vec![]),
            WriteOp::ConnectHead {
                head: head_of(second_hash, &second),
            },
            WriteOp::PutBlockUndo {
                block_hash: second_hash,
                undo: BlockUndo::default(),
            },
            WriteOp::PutBlockSignerKeys {
                block_hash: second_hash,
                signer_keys: vec![],
            },
            WriteOp::PutBlockReleases {
                block_hash: second_hash,
                releases: vec![release(hash_b, ReleaseEffect::Released)],
            },
            WriteOp::PutTransferStatus {
                tx_hash: hash_b,
                block_hash: second_hash,
                entry: TransferStatusEntry::Examined(ReleaseEffect::Released),
            },
        ],
        vec![
            WriteOp::DisconnectHead {
                new_head: head_of(first_hash, &first),
            },
            WriteOp::DeleteBlockUndo {
                block_hash: second_hash,
            },
            WriteOp::DeleteBlockSignerKeys {
                block_hash: second_hash,
            },
            WriteOp::DeleteBlockReleases {
                block_hash: second_hash,
            },
            // The second block's entry goes, the first block's of the same transfer stays, and
            // an entry the block does not have deletes nothing.
            WriteOp::DeleteTransferStatus {
                tx_hash: hash_b,
                block_hash: second_hash,
            },
            WriteOp::DeleteTransferStatus {
                tx_hash: hash_a,
                block_hash: second_hash,
            },
            WriteOp::SetBlockStatus {
                block_hash: side_hash,
                status: BlockStatus::StateInvalid,
            },
            // A status for a block that is not stored changes nothing.
            WriteOp::SetBlockStatus {
                block_hash: BlockHash::from([0xee; 32]),
                status: BlockStatus::StateInvalid,
            },
        ],
        // A signed copy can supersede a proven body.
        vec![
            WriteOp::MarkProven {
                entry: entry_a,
                after: genesis_hash,
            },
            WriteOp::MarkProven {
                entry: entry_b,
                after: first_hash,
            },
        ],
        vec![WriteOp::PutTx {
            tx_hash: hash_b,
            transaction: transaction(2, 0),
        }],
    ]
}

/// What the trait reads of one transaction.
#[derive(Debug, PartialEq, Eq)]
struct TxContents {
    tx_hash: TxHash,
    row: Option<Transaction>,
    body: Option<TxBody>,
    held: bool,
    blocks_including: Vec<(BlockHash, u32)>,
    proven_by: Option<BlockHash>,
    listed_copy: Option<Transaction>,
}

/// What the tables hold of one stored block.
#[derive(Debug, PartialEq, Eq)]
struct BlockRows {
    block_hash: BlockHash,
    header: StoredHeader,
    aux_pow: Option<AuxPow>,
    tx_list: Option<Vec<TxListEntry>>,
}

/// What the trait reads of the transaction `entry` names and of the copy its keys signed,
/// stored or not.
fn tx_contents(storage: &impl Storage, entry: &TxListEntry) -> TxContents {
    let tx_hash = entry.tx_hash;
    let mut blocks_including = storage.blocks_including(tx_hash);
    blocks_including.sort();
    TxContents {
        tx_hash,
        row: storage.tx(tx_hash),
        body: storage.tx_body(tx_hash),
        held: storage.has_tx(tx_hash),
        blocks_including,
        proven_by: storage.proven_by(entry),
        listed_copy: storage.listed_tx(entry),
    }
}

fn release(tx_hash: TxHash, effect: ReleaseEffect) -> ReleaseListEntry {
    ReleaseListEntry { tx_hash, effect }
}

fn signer_keys(owner_bits: u16, custody_bits: u16) -> SignerKeys {
    SignerKeys {
        owner_keys: KeyBits::from_bits(owner_bits).unwrap(),
        custody_keys: KeyBits::from_bits(custody_bits).unwrap(),
    }
}

/// Everything the trait reads, in a comparable order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Contents {
    txs: Vec<TxContents>,
    /// The bodies of the known transactions, read in one go.
    bodies_read_together: Vec<Option<TxBody>>,
    /// The bodies that match the requested signer keys, in one read.
    listed_bodies: Vec<Option<TxBody>>,
    blocks: Vec<BlockRows>,
    /// The undo record of every stored block, `None` for a block that has none.
    block_undos: Vec<Option<BlockUndo>>,
    /// The keys that signed the transactions of every stored block, `None` for a block that
    /// has none.
    block_signer_keys: Vec<Option<Vec<SignerKeys>>>,
    /// The list of releases of every stored block, `None` for a block that has none.
    block_releases: Vec<Option<Vec<ReleaseListEntry>>>,
    /// The entries of the status index of each transaction of the script.
    transfer_status: Vec<Vec<(BlockHash, TransferStatusEntry)>>,
    main_chain: Vec<Option<BlockHash>>,
    head: Option<ChainHead>,
    accounts: Vec<AccountRecord>,
    /// The policy row of each account the script uses, `None` for one that set no policy.
    account_policy_states: Vec<Option<AccountPolicyState>>,
    /// The queue of delayed transfers, from its head to its end.
    queued_transfers: Vec<(DelayedTransferKey, DelayedTransfer)>,
    next_delayed_sequence_number: u64,
    scores: Vec<(IpAddr, u8)>,
}

/// Every row of the queue of delayed transfers, in the order the storage reads them: each
/// read starts at the least key above the row before, and the first at the least key.
fn queue_rows(storage: &impl Storage) -> Vec<(DelayedTransferKey, DelayedTransfer)> {
    let mut rows = Vec::new();
    let mut from = Some(queue_key(0, 0));
    while let Some(key) = from {
        let Some((found_key, delayed_transfer)) = storage.first_delayed_transfer(key) else {
            break;
        };
        assert!(found_key >= key, "{found_key:?} is below {key:?}");
        rows.push((found_key, delayed_transfer));
        from = found_key.successor();
    }
    rows
}

fn assert_same_contents(on_disk: &impl TestStorage, in_memory: &MemoryStorage) {
    let expected = contents(in_memory);
    assert_eq!(contents(on_disk), expected);

    // Each transaction in this script has one body and one entry, even when
    // multiple blocks list it or a mark replaces its signatures.
    let mut expected_hashes: Vec<_> = expected
        .txs
        .iter()
        .filter(|tx| tx.held)
        .map(|tx| tx.tx_hash)
        .collect();
    expected_hashes.sort_unstable();
    let hashes: Vec<_> = on_disk
        .table_rows(TX_BODIES.name())
        .into_iter()
        .map(|(hash, _)| TxHash::from(<[u8; 32]>::try_from(hash).unwrap()))
        .collect();
    assert_eq!(hashes, expected_hashes);
    assert_eq!(on_disk.table_rows(TXS.name()).len(), hashes.len());
}

pub(crate) fn contents(storage: &impl Storage) -> Contents {
    let known_txs = [transaction(1, 0), transaction(2, 0), transaction(3, 0)];
    let entries = known_txs.each_ref().map(listed_entry);
    let known_tx_hashes = entries.each_ref().map(|entry| entry.tx_hash);
    let bodies_read_together = storage.tx_bodies(&known_tx_hashes);
    let listed_bodies = storage.listed_bodies(&entries.each_ref());
    // Asked by entry, so a transaction that is no longer stored is looked up too.
    let txs: Vec<TxContents> = entries
        .iter()
        .map(|entry| {
            assert_eq!(storage.has_tx(entry.tx_hash), storage.has_entry(entry));
            tx_contents(storage, entry)
        })
        .collect();
    let mut blocks: Vec<_> = storage
        .headers()
        .into_iter()
        .map(|(block_hash, stored)| {
            assert_eq!(storage.header(block_hash), Some(stored));
            BlockRows {
                block_hash,
                header: stored,
                aux_pow: storage.aux_pow(block_hash),
                tx_list: storage.block_txs(block_hash),
            }
        })
        .collect();
    blocks.sort_by_key(|block| block.block_hash);
    let block_undos = blocks
        .iter()
        .map(|block| storage.block_undo(block.block_hash))
        .collect();
    let block_signer_keys = blocks
        .iter()
        .map(|block| storage.block_signer_keys(block.block_hash))
        .collect();
    let block_releases = blocks
        .iter()
        .map(|block| storage.block_releases(block.block_hash))
        .collect();
    let transfer_status = known_tx_hashes
        .into_iter()
        .map(|tx_hash| storage.transfer_status(tx_hash))
        .collect();
    let mut scores = storage.peer_scores();
    scores.sort();
    let one_by_one: Vec<Option<TxBody>> =
        txs.iter().map(|tx: &TxContents| tx.body.clone()).collect();
    assert_eq!(bodies_read_together, one_by_one);
    assert_eq!(listed_bodies, one_by_one);
    for tx in &txs {
        assert_eq!(tx.row, tx.listed_copy);
        assert_eq!(tx.held, tx.listed_copy.is_some() || tx.proven_by.is_some());
    }
    Contents {
        txs,
        bodies_read_together,
        listed_bodies,
        blocks,
        block_undos,
        block_signer_keys,
        block_releases,
        transfer_status,
        main_chain: (0..4)
            .map(|height| storage.main_chain_at(Height(height)))
            .collect(),
        head: storage.head(),
        accounts: known_txs
            .iter()
            .map(|transaction| storage.account(transaction.body.sender))
            .collect(),
        account_policy_states: known_txs
            .iter()
            .map(|transaction| storage.account_policy_state(transaction.body.sender))
            .collect(),
        queued_transfers: queue_rows(storage),
        next_delayed_sequence_number: storage.next_delayed_sequence_number(),
        scores,
    }
}

fn output(byte: u8) -> ProofOutput {
    ProofOutput([byte; 32])
}

fn chain_proof(last: BlockHash, last_height: u64, byte: u8) -> ChainProof {
    ChainProof {
        format: 255,
        last,
        last_height: Height(last_height),
        output: output(byte),
        proof: ProofBytes::new(vec![byte; 40]).expect("under the cap"),
    }
}

fn covered(owner_bits: u16, custody_bits: u16) -> AuthorizationRecord {
    AuthorizationRecord::Covered {
        owner_keys: KeyBits::from_bits(owner_bits).unwrap(),
        custody_keys: KeyBits::from_bits(custody_bits).unwrap(),
    }
}

/// The block hashes the proven-chain script uses, in chain order.
fn proven_blocks() -> [BlockHash; 3] {
    let (genesis_hash, _) = block(BlockHash::default(), 0, 0);
    let (first_hash, _) = block(genesis_hash, 1, 0);
    let (second_hash, _) = block(first_hash, 2, 0);
    [genesis_hash, first_hash, second_hash]
}

/// Writes that between them use every op of the proven chain (design §8.4): two ranges with
/// their blocks' records, a checkpoint at each end, the latest chain proof stored, replaced,
/// deleted and stored again, and the second range dropped as a reorg drops it.
pub(crate) fn proven_chain_writes() -> Vec<Vec<WriteOp>> {
    let [genesis_hash, first_hash, second_hash] = proven_blocks();
    let first_range = ProvenRange {
        after: genesis_hash,
        last: first_hash,
        last_height: Height(1),
        num_entries: 3,
        digest: output(1),
    };
    let second_range = ProvenRange {
        after: first_hash,
        last: second_hash,
        last_height: Height(2),
        num_entries: 0,
        digest: output(2),
    };
    vec![
        // An interval commits in one write: its ranges, records and proofs.
        vec![
            WriteOp::PutProvenRange { range: first_range },
            WriteOp::PutBlockRecords {
                block_hash: first_hash,
                records: vec![
                    covered(0b1, 0),
                    AuthorizationRecord::NotCovered,
                    covered(0b11, 0b1),
                ],
            },
            WriteOp::PutCheckpoint {
                chain_proof: chain_proof(first_hash, 1, 11),
            },
            WriteOp::PutChainProof {
                chain_proof: chain_proof(first_hash, 1, 11),
            },
        ],
        vec![
            WriteOp::PutProvenRange {
                range: second_range,
            },
            // A block without transactions has records all the same: none.
            WriteOp::PutBlockRecords {
                block_hash: second_hash,
                records: vec![],
            },
            WriteOp::PutCheckpoint {
                chain_proof: chain_proof(second_hash, 2, 12),
            },
            WriteOp::PutChainProof {
                chain_proof: chain_proof(second_hash, 2, 12),
            },
        ],
        // A range written again replaces the row under its `after`.
        vec![WriteOp::PutProvenRange {
            range: ProvenRange {
                digest: output(3),
                ..first_range
            },
        }],
        // A reorg below the second range's end drops it, with what was kept at its end; the
        // chain proof falls back to the checkpoint before.
        vec![
            WriteOp::DeleteProvenRange { after: first_hash },
            WriteOp::DeleteBlockRecords {
                block_hash: second_hash,
            },
            WriteOp::DeleteCheckpoint {
                last_height: Height(2),
            },
            WriteOp::DeleteChainProof,
            WriteOp::DeleteChainProof,
        ],
        vec![WriteOp::PutChainProof {
            chain_proof: chain_proof(first_hash, 1, 11),
        }],
        // Deleting what is not there changes nothing.
        vec![
            WriteOp::DeleteProvenRange { after: second_hash },
            WriteOp::DeleteBlockRecords {
                block_hash: genesis_hash,
            },
            WriteOp::DeleteCheckpoint {
                last_height: Height(9),
            },
        ],
    ]
}

/// Everything the trait reads of the proven chain, for the script's blocks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProvenContents {
    ranges: Vec<Option<ProvenRange>>,
    block_records: Vec<Option<Vec<AuthorizationRecord>>>,
    checkpoint_heights: Vec<Height>,
    checkpoints: Vec<Option<ChainProof>>,
    chain_proof: Option<ChainProof>,
}

pub(crate) fn proven_contents(storage: &impl Storage) -> ProvenContents {
    let blocks = proven_blocks();
    ProvenContents {
        ranges: blocks
            .iter()
            .map(|after| storage.proven_range(*after))
            .collect(),
        block_records: blocks
            .iter()
            .map(|block_hash| storage.block_records(*block_hash))
            .collect(),
        checkpoint_heights: storage.checkpoint_heights(),
        checkpoints: (0..4)
            .map(|height| storage.checkpoint(Height(height)))
            .collect(),
        chain_proof: storage.chain_proof(),
    }
}

fn the_proven_chain_reads_back_as_from_the_memory_storage_and_outlives_a_reopen<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    {
        let mut on_disk = open::<S>(&directory);
        assert_eq!(proven_contents(&on_disk), proven_contents(&in_memory));
        assert_eq!(on_disk.checkpoint_heights(), vec![]);
        for (index, ops) in proven_chain_writes().into_iter().enumerate() {
            on_disk.write(ops.clone());
            in_memory.write(ops);
            assert_eq!(
                proven_contents(&on_disk),
                proven_contents(&in_memory),
                "after write {index}"
            );
            if index == 1 {
                // Both ranges, their records and a checkpoint at each end, in height order.
                assert_eq!(on_disk.checkpoint_heights(), vec![Height(1), Height(2)]);
                assert_eq!(on_disk.chain_proof().unwrap().last_height, Height(2));
                assert_eq!(on_disk.block_records(proven_blocks()[2]), Some(vec![]));
            }
        }
    }
    // What the script leaves: the first range as written the second time, its block's records,
    // its checkpoint, and the chain proof at it.
    let [genesis_hash, first_hash, second_hash] = proven_blocks();
    let reopened = open::<S>(&directory);
    assert_eq!(proven_contents(&reopened), proven_contents(&in_memory));
    let kept = reopened.proven_range(genesis_hash).unwrap();
    assert_eq!(
        (kept.last, kept.num_entries, kept.digest),
        (first_hash, 3, output(3))
    );
    assert_eq!(reopened.proven_range(first_hash), None);
    assert_eq!(
        reopened.block_records(first_hash),
        Some(vec![
            covered(0b1, 0),
            AuthorizationRecord::NotCovered,
            covered(0b11, 0b1)
        ])
    );
    assert_eq!(reopened.block_records(second_hash), None);
    assert_eq!(reopened.checkpoint_heights(), vec![Height(1)]);
    assert_eq!(
        reopened.checkpoint(Height(1)),
        Some(chain_proof(first_hash, 1, 11))
    );
    assert_eq!(reopened.chain_proof(), Some(chain_proof(first_hash, 1, 11)));
}

#[test]
fn every_write_of_the_proven_chain_is_synced() {
    // They are written with the state they authorize and dropped with the blocks they cover:
    // a crash must not leave a state without the proof it was committed on, or bring back a
    // range a reorg dropped.
    for ops in proven_chain_writes() {
        for op in ops {
            assert!(op.must_survive_a_crash(), "{op:?}");
        }
    }
}

fn a_new_database_is_empty<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    assert_same_contents(&open::<S>(&directory), &MemoryStorage::new());
}

fn test_block_bodies_read_effects_by_inclusion_and_keep_missing_slots<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<S>(&directory);
    let (block, stored) = block(BlockHash::default(), 1, 7);
    let paid = transaction(1, 0);
    let queued = transaction(2, 0);
    let hashes = [
        paid.tx_hash(ChainId::DEVNET),
        TxHash::from([0; 32]),
        queued.tx_hash(ChainId::DEVNET),
    ];
    disk.write(vec![
        store_block(
            stored,
            vec![
                signed_tx(paid),
                BlockTx::Proven {
                    entry: listed_entry(&queued),
                    body: queued.body,
                    after: stored.header.parent_hash,
                },
            ],
        ),
        WriteOp::PutTransferStatus {
            tx_hash: hashes[2],
            block_hash: block,
            entry: TransferStatusEntry::Requested { release_time: 100 },
        },
    ]);
    let bodies = disk.block_bodies(&hashes, Some(block));
    assert_eq!(
        bodies[0].as_ref().unwrap().effect,
        Some(TransferEffect::Paid)
    );
    assert!(bodies[1].is_none());
    assert_eq!(
        bodies[2].as_ref().unwrap().effect,
        Some(TransferEffect::Delayed)
    );
    let raw = disk.block_bodies(&hashes, None);
    assert!(raw[2].as_ref().unwrap().effect.is_none());
}

fn every_write_reads_back_as_from_the_memory_storage<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    let mut in_memory = MemoryStorage::new();
    for ops in writes() {
        on_disk.write(ops.clone());
        in_memory.write(ops);
        assert_same_contents(&on_disk, &in_memory);
    }
    // The script ends with something in every table.
    let end = contents(&on_disk);
    assert_eq!(end.head.unwrap().height, Height(1));
    assert_eq!(end.main_chain.iter().flatten().count(), 2);
    assert_eq!(end.blocks.len(), 4);
    assert_eq!(end.scores.len(), 2);
    // The queue reads in key order whatever the order of the writes, and its end is the
    // greatest release time.
    assert_eq!(
        end.queued_transfers,
        vec![
            (queue_key(120, 2), queued_transfer(3)),
            (queue_key(180, 0), queued_transfer(1)),
            (queue_key(u64::MAX, 3), queued_transfer(4)),
        ]
    );
    assert_eq!(end.next_delayed_sequence_number, 4);
    // The first transaction keeps its mark. The second and third have signatures.
    let (genesis_hash, _) = block(BlockHash::default(), 0, 0);
    let proven: Vec<Option<BlockHash>> = end.txs.iter().map(|tx| tx.proven_by).collect();
    assert_eq!(proven, vec![Some(genesis_hash), None, None]);
}

fn transactions_read_in_one_go_are_those_read_one_by_one_in_order<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    let (held, other, never_written) = (transaction(1, 0), transaction(2, 0), transaction(3, 0));
    on_disk.write(vec![
        WriteOp::PutTx {
            tx_hash: held.tx_hash(ChainId::DEVNET),
            transaction: held.clone(),
        },
        WriteOp::PutTx {
            tx_hash: other.tx_hash(ChainId::DEVNET),
            transaction: other.clone(),
        },
    ]);
    let entries = [
        listed_entry(&other),
        listed_entry(&never_written),
        listed_entry(&held),
        listed_entry(&other),
    ];
    assert_eq!(
        on_disk.listed_bodies(&entries.each_ref()),
        vec![
            Some(other.body.clone()),
            None,
            Some(held.body.clone()),
            Some(other.body.clone())
        ]
    );
    assert_eq!(on_disk.listed_bodies(&[]), vec![]);
    assert_eq!(
        entries.each_ref().map(|entry| on_disk.listed_tx(entry)),
        [Some(other.clone()), None, Some(held), Some(other)]
    );
}

/// The same payment can be listed with different signer keys and signature bytes.
pub(crate) fn copy_of(payment: &Transaction, signer: u8, signature: u8) -> Transaction {
    Transaction {
        body: payment.body.clone(),
        authorization: transaction(signer, u64::from(signature)).authorization,
    }
}

fn node<S: Storage>(storage: S) -> Node<S, FixedTargetRules> {
    let config = NodeConfig {
        chain_id: ChainId::DEVNET,
        relay_txs: true,
        upgrades: Upgrades::LAUNCH_ALONE,
        min_version: ProtocolVersion::V1,
        max_version: ProtocolVersion::V1,
        genesis: GenesisParams {
            timestamp: 1_700_000_000,
            difficulty_target: CompactTarget::EASIEST,
        },
        genesis_accounts: vec![],
        signature_schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        block_gas_limit: BLOCK_GAS_LIMIT,
        fee_params: FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap(),
        delay_params: DelayParams::new(BLOCK_GAS_LIMIT).unwrap(),
        max_txs_per_block: 8,
        max_headers_per_reply: 3,
        max_pending_headers_per_peer: 6,
        max_blocks_in_flight_per_peer: 2,
        max_sync_txs_per_pass: 4_096,
        max_pending_blocks_per_peer: 8,
        max_held_bytes: 1 << 20,
        block_interval_secs: 10,
        max_future_timestamp_secs: 60,
        pending_forget_intervals: 3,
        pool_limits: PoolLimits {
            max_txs: 8,
            max_bytes: 1 << 20,
        },
        pool_tx_ttl_secs: 3_600,
        replace_bump_percent: 10,
        account_cache_size: 16,
        request_timeout_secs: 5,
        inbound_tx_request_delay_millis: 300,
        inbound_tx_wait_secs: 0,
        max_tx_requests_in_flight_per_peer: 256,
        max_tx_announces_tracked_per_peer: 4_096,
        invalid_cache_size: 16,
        known_inventory_size: 64,
        producer: None,
        replace_proven_signatures: false,
        checkpoint_cap: None,
        retention: Retention::unpruned(),
        prune_batch_txs: PruneBatchTxs::DEFAULT,
    };
    let rules = FixedTargetRules {
        target: CompactTarget::EASIEST,
        reward: Amount(1_000),
    };
    Node::new(config, storage, rules, 1_700_000_000).unwrap()
}

fn test_a_node_serves_both_listed_copies_across_a_chain_switch_and_reopen<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = node(open::<S>(&directory)).into_storage();
    let genesis = disk.head().unwrap();
    let (first_hash, first) = block(genesis.hash, 1, 1);
    let (second_hash, second) = block(genesis.hash, 1, 2);
    let payment = transaction(1, 0);
    let other_copy = copy_of(&payment, 2, 1);
    disk.write(vec![
        store_block(first, vec![signed_tx(payment.clone())]),
        store_block(second, vec![signed_tx(other_copy.clone())]),
        WriteOp::ConnectHead {
            head: head_of(first_hash, &first),
        },
    ]);
    let check = |disk: S, head| {
        let mut node = node(disk);
        assert_eq!(node.head().hash, head);
        let now = 1_700_000_000;
        let peer = PeerId(1);
        node.peer_connected(
            peer,
            IpAddr::from([127, 0, 0, 1]),
            Direction::Outbound,
            ConnectionNonce(1),
            now,
        );
        node.handle_message(
            peer,
            Message::Handshake(Handshake {
                version: ProtocolVersion::V1,
                chain_id: node.config().chain_id,
                relay_txs: true,
                head,
                work: node.head().total_work,
                nonce: ConnectionNonce(2),
            }),
            now,
        );
        node.drain_actions();
        for (hash, copy) in [(first_hash, &payment), (second_hash, &other_copy)] {
            let entries = node.storage().block_txs(hash).unwrap();
            assert_eq!(entries, vec![listed_entry(copy)]);
            assert_eq!(node.storage().block_copies(hash), Some(vec![copy.clone()]));
            node.handle_message(peer, Message::GetListedTxs(entries), now);
            assert_eq!(
                node.drain_actions(),
                vec![NodeAction::Send {
                    peer,
                    message: Message::Txs(TxsReply {
                        txs: vec![copy.clone()],
                        not_found: vec![]
                    }),
                }]
            );
        }
        node.into_storage()
    };
    let mut disk = check(disk, first_hash);
    disk.write(vec![
        WriteOp::DisconnectHead { new_head: genesis },
        WriteOp::ConnectHead {
            head: head_of(second_hash, &second),
        },
    ]);
    drop(check(disk, second_hash));
    check(open::<S>(&directory), second_hash);
}

fn test_forks_listing_the_same_keys_share_one_body_and_the_first_authorization<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<S>(&directory);
    let payment = transaction(1, 0);
    let other_copy = copy_of(&payment, 1, 1);
    let (first_hash, first) = block(BlockHash::default(), 1, 1);
    let (second_hash, second) = block(BlockHash::default(), 1, 2);
    disk.write(vec![
        store_block(first, vec![signed_tx(payment.clone())]),
        store_block(second, vec![signed_tx(other_copy)]),
    ]);
    let entry = listed_entry(&payment);
    let key = entry.storage_key();
    assert_eq!(&key[..32], entry.tx_hash.as_bytes());
    assert_eq!(&key[32..], entry.signer_keys_hash().as_bytes());
    assert_eq!(
        disk.table_rows(TXS.name()),
        vec![(key.to_vec(), payment.authorization.encode())]
    );
    assert_eq!(
        disk.table_rows(TX_BODIES.name()),
        vec![(entry.tx_hash.as_bytes().to_vec(), payment.body.encode())]
    );
    for hash in [first_hash, second_hash] {
        assert_eq!(disk.block_copies(hash), Some(vec![payment.clone()]));
    }
}

fn test_a_mark_replaces_only_its_listed_signatures<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<S>(&directory);
    let payment = transaction(1, 0);
    // Put the mark first in a hash scan so finding the signed copy requires moving past it.
    let mut copies = [payment.clone(), copy_of(&payment, 2, 2)];
    copies.sort_by_key(|copy| listed_entry(copy).storage_key());
    let [covered_copy, uncovered_copy] = copies;
    let covered_entry = listed_entry(&covered_copy);
    let uncovered_entry = listed_entry(&uncovered_copy);
    let after = BlockHash::from([8; 32]);
    let (first_hash, first) = block(after, 1, 1);
    let (second_hash, second) = block(after, 1, 2);
    let (third_hash, third) = block(after, 1, 3);
    disk.write(vec![
        store_block(first, vec![signed_tx(covered_copy.clone())]),
        store_block(second, vec![signed_tx(uncovered_copy.clone())]),
        WriteOp::MarkProven {
            entry: covered_entry.clone(),
            after,
        },
        store_block(third, vec![signed_tx(covered_copy)]),
    ]);
    drop(disk);
    let disk = open::<S>(&directory);
    assert_eq!(disk.block_copies(first_hash), None);
    assert_eq!(disk.block_copies(third_hash), None);
    assert_eq!(disk.proven_by(&covered_entry), Some(after));
    assert_eq!(disk.listed_tx(&covered_entry), None);
    assert_eq!(disk.tx_body(covered_entry.tx_hash), Some(payment.body));
    assert_eq!(disk.proven_by(&uncovered_entry), None);
    assert_eq!(
        disk.block_copies(second_hash),
        Some(vec![uncovered_copy.clone()])
    );
    assert_eq!(disk.tx(uncovered_entry.tx_hash), Some(uncovered_copy));
}

fn test_an_existing_body_cannot_supply_a_missing_entry<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<S>(&directory);
    let payment = transaction(1, 0);
    let other_entry = listed_entry(&copy_of(&payment, 2, 1));
    let (_, stored) = block(BlockHash::default(), 1, 1);
    disk.write(vec![
        WriteOp::PutTx {
            tx_hash: payment.tx_hash(ChainId::DEVNET),
            transaction: payment,
        },
        store_block(stored, vec![BlockTx::Stored(other_entry)]),
    ]);
}

fn test_even_a_proven_entry_requires_a_stored_body<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<S>(&directory);
    let (hash, stored) = block(BlockHash::default(), 1, 1);
    let payment = transaction(1, 0);
    let entry = listed_entry(&payment);
    let tx_hash = entry.tx_hash;
    disk.write(vec![store_block(
        stored,
        vec![BlockTx::Proven {
            entry,
            body: payment.body,
            after: stored.header.parent_hash,
        }],
    )]);
    disk.remove_row(TX_BODIES.name(), tx_hash.as_bytes());
    disk.block_copies(hash);
}

fn recovery_rejects_a_missing_height_and_a_mismatched_head<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<S>(&directory);
    for ops in writes() {
        storage.write(ops);
        if storage.head().unwrap().height == Height(2) {
            break;
        }
    }
    let head = storage.head().unwrap();
    assert_eq!(head.height, Height(2));
    storage.remove_row(MAIN_CHAIN.name(), &1_u64.to_be_bytes());
    drop(storage);

    let mut storage = open::<S>(&directory);
    assert_eq!(
        ChainIndex::from_storage(&storage).unwrap_err(),
        ChainRecoveryError::MissingHeight(Height(1))
    );
    assert_eq!(storage.head(), Some(head));
    assert_eq!(storage.account(sender_address(1)), account(900, 1));

    let first = storage.header(head.hash).unwrap().header.parent_hash;
    let first_head = head_of(first, &storage.header(first).unwrap());
    storage.write(vec![WriteOp::ConnectHead { head: first_head }]);
    assert_eq!(
        ChainIndex::from_storage(&storage).unwrap_err(),
        ChainRecoveryError::HeadMismatch(Height(1))
    );
}

fn a_reopened_database_holds_every_write<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    for ops in writes() {
        let mut on_disk = open::<S>(&directory);
        on_disk.write(ops.clone());
        in_memory.write(ops);
        drop(on_disk);
        assert_same_contents(&open::<S>(&directory), &in_memory);
    }
}

/// A copy of the file of a database still open is the file a killed process leaves: nothing
/// that a close writes is in it.
#[test]
fn a_file_left_by_a_killed_process_opens_without_a_full_repair() {
    let last_synced = writes()
        .iter()
        .rposition(|ops| ops.iter().any(WriteOp::must_survive_a_crash))
        .unwrap();
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<RedbStorage>(&directory);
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
    let open_result = Database::builder()
        .set_repair_callback(|repair| repair.abort())
        .create(killed_copy.path().join("chain.redb"));
    assert!(open_result.is_ok(), "{:?}", open_result.err());
    drop(open_result);

    assert_same_contents(&open::<RedbStorage>(&killed_copy), &in_memory);
}

fn a_write_is_applied_in_order<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<S>(&directory);
    let ip = "10.0.0.1".parse().unwrap();
    storage.write(vec![
        WriteOp::PutScore { ip, score: 1 },
        WriteOp::PutScore { ip, score: 2 },
    ]);
    assert_eq!(storage.peer_scores(), vec![(ip, 2)]);
}

#[test]
fn a_file_another_process_holds_open_is_refused() {
    let directory = TempDir::new().unwrap();
    let _held = open::<RedbStorage>(&directory);
    let error = RedbStorage::open(directory.path().join("chain.redb")).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

const HASH_ONLY_TXS: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new("txs");

#[test]
fn test_a_database_without_a_marker_is_refused_without_changing_its_rows() {
    let marks: TableDefinition<'_, HashKey, HashKey> = TableDefinition::new("proven_txs");
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("chain.redb");
    let whole = transaction(1, 0);
    let tx_hash = *whole.tx_hash(ChainId::DEVNET).as_bytes();
    {
        let database = Database::create(&path).unwrap();
        let write = database.begin_write().unwrap();
        {
            let mut chain_meta = write.open_table(CHAIN_META).unwrap();
            chain_meta
                .insert("unrelated", 15_u64.to_be_bytes().as_slice())
                .unwrap();
            write
                .open_table(HASH_ONLY_TXS)
                .unwrap()
                .insert(&tx_hash, whole.encode().as_slice())
                .unwrap();
            write
                .open_table(marks)
                .unwrap()
                .insert(&tx_hash, &[9; 32])
                .unwrap();
        }
        write.commit().unwrap();
    }
    let error = RedbStorage::open(&path).unwrap_err();
    assert!(
        matches!(&error, OpenError::FormatVersion { found } if found.is_empty()),
        "{error}"
    );

    let database = Database::create(&path).unwrap();
    let read = database.begin_read().unwrap();
    let chain_meta = read.open_table(CHAIN_META).unwrap();
    // The transaction is still whole in `txs`, and no table of this build was created.
    let txs = read.open_table(HASH_ONLY_TXS).unwrap();
    assert_eq!(
        txs.get(&tx_hash).unwrap().unwrap().value(),
        whole.encode().as_slice()
    );
    assert_eq!(
        read.open_table(marks)
            .unwrap()
            .get(&tx_hash)
            .unwrap()
            .unwrap()
            .value(),
        &[9; 32]
    );
    assert_eq!(
        chain_meta.get("unrelated").unwrap().unwrap().value(),
        15_u64.to_be_bytes().as_slice()
    );
    assert!(chain_meta.get(FORMAT_VERSION_KEY).unwrap().is_none());
    assert!(read.open_table(TX_BODIES).is_err());
    assert!(read.open_table(HEADERS).is_err());
}

#[test]
fn test_incompatible_transaction_index_requires_a_fresh_directory() {
    let directory = file_with_meta_row(FORMAT_VERSION_KEY, &format_marker(FORMAT_VERSION));
    let path = directory.path().join("chain.redb");
    {
        let database = Database::open(&path).unwrap();
        let write = database.begin_write().unwrap();
        let hash_only: MultimapTableDefinition<'_, HashKey, HashKey> =
            MultimapTableDefinition::new("tx_blocks");
        write.open_multimap_table(hash_only).unwrap();
        write.commit().unwrap();
    }
    assert_fresh_directory_required(&path);
}

#[test]
fn test_a_database_with_transaction_hashes_as_the_only_keys_requires_a_fresh_directory() {
    let directory = file_with_meta_row(FORMAT_VERSION_KEY, &format_marker(FORMAT_VERSION));
    let path = directory.path().join("chain.redb");
    let payment = transaction(1, 0);
    let hash = payment.tx_hash(ChainId::DEVNET);
    {
        let database = Database::open(&path).unwrap();
        let write = database.begin_write().unwrap();
        write
            .open_table(HASH_ONLY_TXS)
            .unwrap()
            .insert(hash.as_bytes(), payment.encode().as_slice())
            .unwrap();
        write.commit().unwrap();
    }
    assert_fresh_directory_required(&path);
    let database = Database::open(&path).unwrap();
    let table = database
        .begin_read()
        .unwrap()
        .open_table(HASH_ONLY_TXS)
        .unwrap();
    assert_eq!(
        table.get(hash.as_bytes()).unwrap().unwrap().value(),
        payment.encode()
    );
}

fn assert_fresh_directory_required(path: &Path) {
    let before = tables_and_meta_rows(path);
    let error = RedbStorage::open(path).unwrap_err();
    assert!(
        matches!(
            error,
            OpenError::Tables(redb::Error::TableTypeMismatch { .. })
        ),
        "{error}"
    );
    assert!(
        error.to_string().ends_with(
            ", this build requires a fresh data directory for the current storage layout"
        ),
        "{error}"
    );
    assert_eq!(tables_and_meta_rows(path), before);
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
        let error = RedbStorage::open(&path).unwrap_err();
        assert!(
            matches!(&error, OpenError::FormatVersion { found } if found == &marker),
            "{error}"
        );
        assert_eq!(tables_and_meta_rows(&path), before);
    }
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("chain.redb");
    for _ in 0..2 {
        drop(RedbStorage::open(&path).unwrap());
        assert_eq!(
            tables_and_meta_rows(&path).1,
            vec![(FORMAT_VERSION_KEY.to_string(), expected.to_vec())]
        );
    }
}

fn an_aux_pow_is_stored_with_its_block_and_outlives_a_reopen<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let (genesis_hash, genesis) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let mut storage = open::<S>(&directory);
    storage.write(vec![
        WriteOp::PutBlock {
            block_hash: genesis_hash,
            stored: genesis,
            aux_pow: None,
            transactions: vec![],
        },
        WriteOp::PutBlock {
            block_hash: first_hash,
            stored: first,
            aux_pow: Some(Box::new(aux_pow_of(&first))),
            transactions: vec![],
        },
    ]);
    // A status change rewrites the header row and leaves the AuxPoW alone.
    storage.write(vec![WriteOp::SetBlockStatus {
        block_hash: first_hash,
        status: BlockStatus::StateInvalid,
    }]);
    let check = |storage: &S| {
        assert_eq!(storage.aux_pow(first_hash), Some(aux_pow_of(&first)));
        assert_eq!(storage.aux_pow(genesis_hash), None);
        assert_eq!(storage.aux_pow(BlockHash::from([0xee; 32])), None);
        assert_eq!(
            storage.header(first_hash).map(|stored| stored.status),
            Some(BlockStatus::StateInvalid)
        );
    };
    check(&storage);
    drop(storage);
    check(&open::<S>(&directory));
}

fn a_database_stays_bound_to_the_network_params_it_was_first_given<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<S>(&directory);
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    let other = OtherNetwork {
        stored: b"network 1".to_vec(),
    };
    assert_eq!(storage.bind_to_network(b"network 2"), Err(other.clone()));
    drop(storage);
    // Across opens too, and a refused call did not replace what is stored.
    let mut reopened = open::<S>(&directory);
    assert_eq!(reopened.bind_to_network(b"network 2"), Err(other));
    assert_eq!(reopened.bind_to_network(b"network 1"), Ok(()));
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
    let error = RedbStorage::open(&path).unwrap_err();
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
    let mut storage = open::<RedbStorage>(&directory);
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
        let error = RedbStorage::open(&path).unwrap_err();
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

/// The address of generated account `index`.
fn generated_address(index: u8) -> Address {
    public_key(index).address()
}

/// The hash of generated block `index`.
fn generated_block_hash(index: u8) -> BlockHash {
    BlockHash::from([index; 32])
}

const NUM_GENERATED_ACCOUNTS: u8 = 5;
const NUM_GENERATED_BLOCKS: u8 = 3;

/// A record of a generated account: the empty one, which is no row, or any other.
fn generated_record() -> impl proptest::strategy::Strategy<Value = AccountRecord> {
    prop_oneof![
        1 => Just(AccountRecord::default()),
        3 => (any::<u128>(), any::<u64>(), any::<u128>()).prop_map(
            |(balance, nonce, waiting_fees)| AccountRecord {
                waiting_fees: Amount(waiting_fees),
                ..account(balance, nonce)
            }
        ),
    ]
}

/// A row of any state table, over a few keys so that writes meet on the same rows.
fn generated_state_row() -> impl proptest::strategy::Strategy<Value = StateRow> {
    prop_oneof![
        (0..NUM_GENERATED_ACCOUNTS, generated_record())
            .prop_map(|(index, record)| StateRow::Account(generated_address(index), record)),
        (
            0..NUM_GENERATED_ACCOUNTS,
            proptest::option::weighted(0.75, generated_account_policy_state())
        )
            .prop_map(|(index, policy_state)| StateRow::AccountPolicyState(
                generated_address(index),
                policy_state
            )),
        (
            generated_queue_key(),
            proptest::option::weighted(0.75, generated_queued_transfer())
        )
            .prop_map(|(key, delayed_transfer)| StateRow::DelayedTransfer(key, delayed_transfer)),
        (0..NUM_GENERATED_ACCOUNTS, generated_watcher())
            .prop_map(|(index, watcher)| StateRow::Watcher(generated_address(index), watcher)),
        // No transfer was ever queued, which is no row, or any number of them were.
        prop_oneof![1 => Just(0), 3 => any::<u64>()].prop_map(StateRow::DelayedSequence),
    ]
}

/// A write of the state or of an undo record, over a few accounts, requests and blocks so
/// that writes meet on the same rows.
fn generated_state_op() -> impl proptest::strategy::Strategy<Value = WriteOp> {
    // Undo records require distinct keys in key order.
    let block_undo = proptest::collection::vec(generated_state_row(), 0..8).prop_map(|rows| {
        let rows_by_key: std::collections::BTreeMap<_, _> =
            rows.into_iter().map(|row| (row.key(), row)).collect();
        BlockUndo {
            rows_before: rows_by_key.into_values().collect(),
        }
    });
    prop_oneof![
        4 => generated_state_row().prop_map(WriteOp::PutStateRow),
        2 => (0..NUM_GENERATED_BLOCKS, block_undo).prop_map(|(index, undo)| {
            WriteOp::PutBlockUndo {
                block_hash: generated_block_hash(index),
                undo,
            }
        }),
        1 => (0..NUM_GENERATED_BLOCKS).prop_map(|index| WriteOp::DeleteBlockUndo {
            block_hash: generated_block_hash(index),
        }),
    ]
}

/// The state tables, in the order of [`expected_state_tables`].
const STATE_TABLES: [&str; 5] = [
    "accounts",
    "account_policy_states",
    "watcher_history",
    "delayed_transfers",
    "delayed_meta",
];

/// The rows of the state tables as the database holds them.
fn state_tables(storage: &impl TestStorage) -> [TableRows; 5] {
    STATE_TABLES.map(|table| storage.table_rows(table))
}

/// The rows of the state tables that hold `in_memory`'s state: one per row, none for an
/// absent one, each table in key order, which is the table's.
fn expected_state_tables(in_memory: &MemoryStorage) -> [TableRows; 5] {
    let mut tables = [const { TableRows::new() }; 5];
    let [
        accounts,
        policies,
        watchers,
        delayed_transfers,
        delayed_meta,
    ] = &mut tables;
    for row in in_memory.state_rows() {
        match row {
            StateRow::Account(address, record) => {
                accounts.push((address.as_bytes().to_vec(), encode_account(&record)));
            }
            StateRow::AccountPolicyState(address, policy) => {
                let policy = policy.expect("a row that is there is not absent");
                policies.push((address.as_bytes().to_vec(), policy.encode()));
            }
            StateRow::Watcher(address, watcher) => {
                watchers.push((address.as_bytes().to_vec(), watcher.encode()));
            }
            StateRow::DelayedTransfer(key, delayed_transfer) => {
                let delayed_transfer = delayed_transfer.expect("a row that is there is not absent");
                delayed_transfers.push((key.to_bytes().to_vec(), delayed_transfer.encode()));
            }
            StateRow::DelayedSequence(next_sequence_number) => {
                delayed_meta.push((
                    NEXT_SEQUENCE_NUMBER_KEY.as_bytes().to_vec(),
                    next_sequence_number.to_be_bytes().to_vec(),
                ));
            }
        }
    }
    tables
}

/// Checks that the two storages read the same state and the same undo records, and that the
/// state tables on disk are the memory storage's state, row for row and byte for byte.
fn assert_same_state_and_undo_records(
    on_disk: &impl TestStorage,
    in_memory: &MemoryStorage,
    block_hashes: &[BlockHash],
) {
    for index in 0..NUM_GENERATED_ACCOUNTS {
        let address = generated_address(index);
        assert_eq!(
            on_disk.account(address),
            in_memory.account(address),
            "account {index}"
        );
        assert_eq!(
            on_disk.account_policy_state(address),
            in_memory.account_policy_state(address),
            "the policy of account {index}"
        );
        assert_eq!(
            on_disk.watcher(address),
            in_memory.watcher(address),
            "watcher {index}"
        );
    }
    // The ordered read, from every generated key: one that holds a row, one between rows, and
    // one past the last.
    for release_time in GENERATED_KEY_PARTS {
        for sequence_number in GENERATED_KEY_PARTS {
            let from = queue_key(release_time, sequence_number);
            assert_eq!(
                on_disk.first_delayed_transfer(from),
                in_memory.first_delayed_transfer(from),
                "the first queued transfer from {from:?}"
            );
        }
    }
    assert_eq!(queue_rows(on_disk), queue_rows(in_memory));
    assert_eq!(
        on_disk.next_delayed_sequence_number(),
        in_memory.next_delayed_sequence_number()
    );
    for block_hash in block_hashes {
        assert_eq!(
            on_disk.block_undo(*block_hash),
            in_memory.block_undo(*block_hash),
            "the undo record of {block_hash:?}"
        );
    }
    assert_eq!(state_tables(on_disk), expected_state_tables(in_memory));
}

/// A generated block: the index of the account it rewards, and its transactions, each one
/// transfer as (sender, recipient, amount) with the accounts by index.
type GeneratedBlock = (u8, Vec<(u8, u8, u128)>);

/// The transactions of `block` against the state `on_disk` holds, each body with the key hash
/// of its sender, which signs it: each nonce is the sender's at that point of the block.
fn generated_txs(
    executor: &Executor,
    on_disk: &impl StateStorage,
    block: &GeneratedBlock,
) -> Vec<(TxBody, Signers)> {
    let mut num_sent = [0u64; NUM_GENERATED_ACCOUNTS as usize];
    block
        .1
        .iter()
        .map(|(sender, recipient, amount)| {
            let sent = &mut num_sent[usize::from(*sender)];
            let nonce = *executor.view(on_disk, generated_address(*sender)).nonce + *sent;
            *sent += 1;
            let body = TxBody {
                version: TransactionVersion::V1,

                sender: generated_address(*sender),
                nonce: Nonce(nonce),
                price: GasPrice(4),
                action: Action::Transfer {
                    triplet_index: TripletIndex::new(0).unwrap(),
                    transfers: Transfers::new(vec![Transfer {
                        recipient: generated_address(*recipient),
                        amount: Amount(*amount),
                    }])
                    .unwrap(),
                },
                metadata: None,
            };
            (
                body,
                Signers::from_single_signers(Some(public_key(*sender)), None),
            )
        })
        .collect()
}

fn assert_listed_entry(
    storage: &impl Storage,
    hash: BlockHash,
    copy: &Transaction,
    proof: Option<BlockHash>,
) {
    let entry = listed_entry(copy);
    assert_eq!(storage.block_txs(hash), Some(vec![entry.clone()]));
    assert_eq!(storage.tx_body(entry.tx_hash).as_ref(), Some(&copy.body));
    assert!(storage.has_entry(&entry));
    assert_eq!(storage.proven_by(&entry), proof);
    assert_eq!(storage.required_proof(&entry), proof);
    let expected_copy = proof.is_none().then_some(copy);
    assert_eq!(storage.listed_tx(&entry).as_ref(), expected_copy);
    assert_eq!(storage.stored_copy(&entry).as_ref(), expected_copy);
}

/// Every write of the state is synced to the disk, so the cases are few.
pub(crate) const NUM_PROPERTY_CASES: u32 = 32;

/// Each step adds a sibling, optionally switches to it and optionally replaces
/// its signatures. Repeated body and key choices must keep any earlier mark.
fn test_all_stored_forks_keep_their_listed_entries<S: TestStorage>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        steps in proptest::collection::vec((0u8..3, 0u8..3, any::<bool>(), any::<bool>()), 2..9),
    )| {
        let directory = TempDir::new().unwrap();
        let mut disk = open::<S>(&directory);
        let mut memory = MemoryStorage::new();
        let (parent_hash, parent) = block(BlockHash::default(), 0, 0);
        let genesis = head_of(parent_hash, &parent);
        let mut blocks = Vec::new();
        let mut marks = HashSet::new();
        let mut head = genesis;
        let ops = vec![
            WriteOp::PutBlock { block_hash: parent_hash, stored: parent, aux_pow: None, transactions: vec![] },
            WriteOp::ConnectHead { head: genesis },
        ];
        memory.write(ops.clone());
        disk.write(ops);
        for (index, (sender, signer, switch, prove)) in steps.into_iter().enumerate() {
            let (hash, header) = block(parent_hash, 1, u8::try_from(index).unwrap());
            let copy = copy_of(&transaction(sender, 0), signer, 0);
            let mut ops = vec![store_block(header, vec![signed_tx(copy.clone())])];
            if index == 0 || switch {
                if index != 0 {
                    ops.push(WriteOp::DisconnectHead { new_head: genesis });
                }
                head = head_of(hash, &header);
                ops.push(WriteOp::ConnectHead { head });
            }
            if prove {
                let entry = listed_entry(&copy);
                marks.insert(entry.clone());
                ops.push(WriteOp::MarkProven { entry, after: parent_hash });
            }
            blocks.push((hash, copy));
            memory.write(ops.clone());
            disk.write(ops);
            prop_assert_eq!(memory.head(), Some(head));
            prop_assert_eq!(disk.head(), Some(head));
            prop_assert_eq!(disk.main_chain().collect::<Vec<_>>(), memory.main_chain().collect::<Vec<_>>());
            for (block_hash, tx) in &blocks {
                let entry = listed_entry(tx);
                let proof = marks.contains(&entry).then_some(parent_hash);
                assert_listed_entry(&memory, *block_hash, tx, proof);
                assert_listed_entry(&disk, *block_hash, tx, proof);
                prop_assert_eq!(disk.block_copies(*block_hash), memory.block_copies(*block_hash));
                prop_assert_eq!(disk.tx(entry.tx_hash), memory.tx(entry.tx_hash));
                let mut inclusions = memory.blocks_including(entry.tx_hash);
                inclusions.sort_unstable();
                prop_assert_eq!(disk.blocks_including(entry.tx_hash), inclusions);
            }
        }
    });
}

/// Differential: after any writes of state rows and undo records, the database reads as the
/// memory storage does, its state tables hold that state byte for byte, with no
/// row for an absent value, and it reads the same once reopened.
fn any_writes_of_state_rows_and_undo_records_read_back_as_from_the_memory_storage<
    S: TestStorage,
>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        writes in proptest::collection::vec(
            proptest::collection::vec(generated_state_op(), 1..6),
            1..6,
        ),
    )| {
        let directory = TempDir::new().unwrap();
        let mut on_disk = open::<S>(&directory);
        let mut in_memory = MemoryStorage::new();
        let block_hashes: Vec<BlockHash> =
            (0..NUM_GENERATED_BLOCKS).map(generated_block_hash).collect();
        for ops in writes {
            on_disk.write(ops.clone());
            in_memory.write(ops);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
        drop(on_disk);
        assert_same_state_and_undo_records(&open::<S>(&directory), &in_memory, &block_hashes);
    });
}

/// Undo, on disk: generated blocks are applied to the state the database holds and reverted
/// newest first from the undo records it holds. After each revert the `accounts` table is
/// byte for byte what it was before the block, and at every step the database reads as the
/// memory storage given the same writes.
fn blocks_applied_then_reverted_leave_the_accounts_table_byte_for_byte_as_it_was<S: TestStorage>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        funded in proptest::collection::vec(
            proptest::prelude::any::<bool>(),
            usize::from(NUM_GENERATED_ACCOUNTS),
        ),
        blocks in proptest::collection::vec(
            (
                0..NUM_GENERATED_ACCOUNTS,
                proptest::collection::vec(
                    (0..NUM_GENERATED_ACCOUNTS, 0..NUM_GENERATED_ACCOUNTS, 1u128..1_000),
                    0..4,
                ),
            ),
            1..5,
        ),
    )| {
        let rules = FixedTargetRules {
            target: CompactTarget::EASIEST,
            reward: Amount(1_000),
        };
        let params=ExecutionParams{chain_id:ChainId::DEVNET,signature_schemes:SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        fee_params: FeeParams::new(GasPrice(1),GasPrice(1_000)).unwrap(),
        delay_params:DelayParams::new(BLOCK_GAS_LIMIT)
            .unwrap(),
        };
        let directory = TempDir::new().unwrap();
        let mut on_disk = open::<S>(&directory);
        let mut in_memory = MemoryStorage::new();
        // A funded account is past its first action, with the policy of its one key.
        let genesis_rows: Vec<WriteOp> = (0..NUM_GENERATED_ACCOUNTS)
            .zip(funded)
            .filter(|(_, funded)| *funded)
            .flat_map(|(index, _)| {
                let address = generated_address(index);
                let policy_state =
                    configured(AccountPolicy::single_key(public_key(index)));
                [
                    StateRow::Account(address, account(1_000_000_000_000, u64::from(index) + 1)),
                    StateRow::AccountPolicyState(address, Some(policy_state)),
                ]
            })
            .map(WriteOp::PutStateRow)
            .collect();
        on_disk.write(genesis_rows.clone());
        in_memory.write(genesis_rows);

        let mut executor = Executor::new(2);
        // Each applied block's header, with the table's bytes before the block.
        let mut applied: Vec<(BlockHeader, TableRows)> = Vec::new();
        let mut block_hashes: Vec<BlockHash> = Vec::new();
        let mut parent_hash = BlockHash::default();
        for block in &blocks {
            let bytes_at_head = on_disk.table_rows(ACCOUNTS.name());
            let txs = generated_txs(&executor, &on_disk, block);
            let signed: Vec<SignedBody<'_>> = txs
                .iter()
                .map(|(body, owner)| SignedBody {
                    body,
                    signers:owner,
                })
                .collect();
            let mut header = BlockHeader {
                upgrade_id: Upgrade::LAUNCH.id,
                parent_hash,
                // One above the last applied block: a block that fails is not on the chain.
                height: Height(u64::try_from(applied.len()).unwrap() + 1),
                tx_list_commitment: Digest::default(),
                release_commitment: starknet_pq_p2p::release_outcome::release_commitment(&[]),
                gas_used: GasAmount(0),
                reward_address: generated_address(block.0),
                timestamp: 1_700_000_000,
                difficulty_target: CompactTarget::EASIEST,
            };
            // The header's `gas_used` is a function of the state: a first attempt without it names
            // the sum, unless a transaction fails or the block is empty.
            let mut apply = |header: &BlockHeader| {
                executor.apply_block(&on_disk, &rules, &params, BLOCK_GAS_LIMIT, header, &signed)
            };
            let mut outcome = apply(&header);
            if let Err(StateFailure::GasMismatch { found, .. }) = outcome {
                header.gas_used = found;
                outcome = apply(&header);
            }
            let Ok(applied_block) = outcome else {
                // A sender that was not funded, still at nonce 0 with no policy: the block
                // is invalid and nothing is written.
                continue;
            };
            let ops = applied_block.writes;
            on_disk.write(ops.clone());
            in_memory.write(ops);
            block_hashes.push(header.hash());
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
            proptest::prop_assert!(on_disk.block_undo(header.hash()).is_some());
            // The keys that signed: each generated sender has one key, its first.
            proptest::prop_assert_eq!(
                on_disk.block_signer_keys(header.hash()),
                Some(vec![
                    SignerKeys {
                        owner_keys: KeyBits::from_bits(0b1).unwrap(),
                        custody_keys: KeyBits::NONE,
                    };
                    txs.len()
                ])
            );
            // The generated chain queues no transfer, so no release phase examines a row.
            proptest::prop_assert_eq!(on_disk.block_releases(header.hash()), Some(Vec::new()));
            applied.push((header, bytes_at_head));
            parent_hash = header.hash();
        }
        while let Some((header, bytes_before_block)) = applied.pop() {
            let undo = on_disk
                .block_undo(header.hash())
                .expect("an applied block has an undo record");
            // No transfer of the generated chain waits and no row is examined: its blocks
            // have no entry in the status index.
            let ops = executor.revert(&header, undo, &[]);
            on_disk.write(ops.clone());
            in_memory.write(ops);
            proptest::prop_assert_eq!(on_disk.table_rows(ACCOUNTS.name()), bytes_before_block);
            proptest::prop_assert_eq!(on_disk.block_undo(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_signer_keys(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_releases(header.hash()), None);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
    });
}

/// A directory holding `chain.redb`, a file whose one row is the `chain_meta` row `key` with
/// the given marker.
fn file_with_meta_row(key: &str, marker: &[u8]) -> TempDir {
    let directory = TempDir::new().unwrap();
    let database = Database::create(directory.path().join("chain.redb")).unwrap();
    let transaction = database.begin_write().unwrap();
    transaction
        .open_table(CHAIN_META)
        .unwrap()
        .insert(key, marker)
        .unwrap();
    transaction.commit().unwrap();
    directory
}

/// The names of the tables of the file at `path`, sorted, and its `chain_meta` rows, by key.
fn tables_and_meta_rows(path: &Path) -> (Vec<String>, Vec<(String, Vec<u8>)>) {
    let database = Database::create(path).unwrap();
    let read = database.begin_read().unwrap();
    let mut table_names: Vec<String> = read
        .list_tables()
        .unwrap()
        .map(|table| table.name().to_string())
        .collect();
    table_names.sort();
    let meta_rows = read
        .open_table(CHAIN_META)
        .unwrap()
        .iter()
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.value().to_string(), value.value().to_vec())
        })
        .collect();
    (table_names, meta_rows)
}

fn test_watcher_undo_restores_a_full_history_after_pruning_and_reopen<S: TestStorage>() {
    let address = sender_address(1);
    let mut full = WatcherState::default();
    let window = Delay::TwoWeeks.seconds();
    for interval in 0..=168 {
        let timestamp = interval * Delay::TwoHours.seconds();
        if interval > 0 {
            full.transition(Delay::Zero, timestamp).unwrap();
        }
        full.transition(Delay::TwoHours, timestamp).unwrap();
    }
    for level in [
        Delay::SixHours,
        Delay::OneDay,
        Delay::TwoDays,
        Delay::FourDays,
        Delay::OneWeek,
        Delay::TwoWeeks,
    ] {
        full.transition(level, window).unwrap();
    }
    assert_eq!(full.history().increases().len(), 175);
    let mut next = full.clone();
    next.transition(Delay::Zero, 2 * window).unwrap();
    // The clear keeps the seven raises exactly at the cutoff.
    assert_eq!(
        next.history().increases(),
        &full.history().increases()[168..]
    );

    let directory = TempDir::new().unwrap();
    let (block_hash, stored) = block(BlockHash::default(), 1, 7);
    let mut disk = open::<S>(&directory);
    let mut memory = MemoryStorage::new();
    let prior = StateRow::Watcher(address, full.clone());
    for ops in [
        vec![WriteOp::PutStateRow(prior.clone())],
        vec![
            WriteOp::PutStateRow(StateRow::Watcher(address, next.clone())),
            WriteOp::PutBlockUndo {
                block_hash,
                undo: BlockUndo {
                    rows_before: vec![prior],
                },
            },
        ],
    ] {
        memory.write(ops.clone());
        disk.write(ops);
        assert_eq!(state_tables(&disk), expected_state_tables(&memory));
    }
    drop(disk);
    let mut disk = open::<S>(&directory);
    assert_eq!(disk.watcher(address), next);
    let undo = disk.block_undo(block_hash).unwrap();
    disk.write(Executor::new(0).revert(&stored.header, undo, &[]));
    assert_eq!(disk.watcher(address), full);
    assert_eq!(disk.block_undo(block_hash), None);
    full.transition(Delay::Zero, 2 * window + 1).unwrap();
    disk.write(vec![WriteOp::PutStateRow(StateRow::Watcher(address, full))]);
    assert_eq!(disk.table_rows(WATCHER_HISTORY.name()), vec![]);
}

/// A block of a stored test chain.
#[derive(Clone, Debug)]
pub(crate) struct ChainBlock {
    pub(crate) block_hash: BlockHash,
    pub(crate) height: Height,
    /// The block's list of transactions, in block order.
    pub(crate) entries: Vec<TxListEntry>,
}

impl ChainBlock {
    /// The block's transactions, in block order.
    fn tx_hashes(&self) -> Vec<TxHash> {
        self.entries.iter().map(|entry| entry.tx_hash).collect()
    }
}

/// The block a test chain has after `parent`, genesis after `None`, with `num_txs`
/// transactions that no other block of the chain lists, and the write that connects it as a
/// node's does: the block with its list and its signed transactions, its undo record above
/// genesis, and the head.
fn next_block_ops(parent: Option<&ChainBlock>, num_txs: u8) -> (ChainBlock, Vec<WriteOp>) {
    let (parent_hash, height) = parent.map_or((BlockHash::default(), 0), |parent| {
        (parent.block_hash, parent.height.0 + 1)
    });
    let (block_hash, stored) = block(parent_hash, height, 0);
    // The height is the nonce: every transaction of the chain differs.
    let transactions: Vec<Transaction> = (0..num_txs)
        .map(|sender| transaction(sender, height))
        .collect();
    let chain_block = ChainBlock {
        block_hash,
        height: Height(height),
        entries: transactions.iter().map(listed_entry).collect(),
    };
    let mut ops = vec![WriteOp::PutBlock {
        block_hash,
        stored,
        aux_pow: None,
        transactions: transactions.into_iter().map(signed_tx).collect(),
    }];
    if height > 0 {
        ops.push(WriteOp::PutBlockUndo {
            block_hash,
            undo: block_undo(height),
        });
    }
    ops.push(WriteOp::ConnectHead {
        head: head_of(block_hash, &stored),
    });
    (chain_block, ops)
}

/// The undo record of the test chain's block at `height`: one account row, which differs from
/// block to block.
fn block_undo(height: u64) -> BlockUndo {
    BlockUndo {
        rows_before: vec![StateRow::Account(
            sender_address(0),
            account(u128::from(height), height),
        )],
    }
}

/// Connects `num_blocks` more blocks to the test chain `blocks` in `storage`, one write each,
/// starting with genesis on an empty chain. Each has `num_txs` transactions.
fn extend_chain(
    storage: &mut impl Storage,
    blocks: &mut Vec<ChainBlock>,
    num_blocks: u64,
    num_txs: u8,
) {
    for _ in 0..num_blocks {
        let (chain_block, ops) = next_block_ops(blocks.last(), num_txs);
        storage.write(ops);
        blocks.push(chain_block);
    }
}

/// What the trait reads of the rows a pruning pass deletes, of what it must leave, and of
/// where it got.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PrunableReads {
    txs: Vec<TxContents>,
    /// The bodies of the entries as a block executes them, read in one go.
    listed_bodies: Vec<Option<TxBody>>,
    /// The list of transactions of each block, `None` for a block that has none.
    block_tx_lists: Vec<Option<Vec<TxListEntry>>>,
    /// The undo record of each block, `None` for a block that has none.
    block_undos: Vec<Option<BlockUndo>>,
    /// The header of each block, which pruning leaves.
    headers: Vec<Option<StoredHeader>>,
    head: Option<ChainHead>,
    prune_floors: PruneFloors,
    prune_leftover: Option<PruneLeftover>,
}

pub(crate) fn prunable_reads(
    storage: &impl Storage,
    entries: &[TxListEntry],
    block_hashes: &[BlockHash],
) -> PrunableReads {
    PrunableReads {
        txs: entries
            .iter()
            .map(|entry| tx_contents(storage, entry))
            .collect(),
        listed_bodies: storage.listed_bodies(&entries.iter().collect::<Vec<_>>()),
        block_tx_lists: block_hashes
            .iter()
            .map(|block_hash| storage.block_txs(*block_hash))
            .collect(),
        block_undos: block_hashes
            .iter()
            .map(|block_hash| storage.block_undo(*block_hash))
            .collect(),
        headers: block_hashes
            .iter()
            .map(|block_hash| storage.header(*block_hash))
            .collect(),
        head: storage.head(),
        prune_floors: storage.prune_floors(),
        prune_leftover: storage.prune_leftover(),
    }
}

/// What the trait reads of a transaction no row is left of, asked by `entry`.
fn no_rows(entry: &TxListEntry) -> TxContents {
    TxContents {
        tx_hash: entry.tx_hash,
        row: None,
        body: None,
        held: false,
        blocks_including: vec![],
        proven_by: None,
        listed_copy: None,
    }
}

pub(crate) fn floors(undo: u64, bodies: u64) -> PruneFloors {
    PruneFloors {
        undo: Height(undo),
        bodies: Height(bodies),
    }
}

/// A database with a test chain of genesis and `num_blocks` blocks above it, each of `num_txs`
/// transactions.
pub(crate) fn stored_chain<S: TestStorage>(
    num_blocks: u64,
    num_txs: u8,
) -> (TempDir, S, Vec<ChainBlock>) {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    let mut blocks = Vec::new();
    extend_chain(&mut on_disk, &mut blocks, num_blocks + 1, num_txs);
    (directory, on_disk, blocks)
}

/// The ops that prune `chain_block` of everything, as the pass does in one batch when no
/// other block lists one of its transactions.
pub(crate) fn prune_whole_block(chain_block: &ChainBlock) -> Vec<WriteOp> {
    vec![
        WriteOp::PruneBlock {
            block_hash: chain_block.block_hash,
            undo: true,
            list: true,
        },
        prune_txs_from(chain_block, 0),
    ]
}

/// The op that prunes `chain_block` of its transactions from `first_position` on, as the pass
/// does when no other block lists one of them.
pub(crate) fn prune_txs_from(chain_block: &ChainBlock, first_position: usize) -> WriteOp {
    prune_txs_between(chain_block, first_position, chain_block.entries.len())
}

/// As [`prune_txs_from`], of the transactions from `first_position` to before `end_position`.
pub(crate) fn prune_txs_between(
    chain_block: &ChainBlock,
    first_position: usize,
    end_position: usize,
) -> WriteOp {
    let entries = chain_block.entries[first_position..end_position].to_vec();
    let listed: Vec<TxHash> = entries.iter().map(|entry| entry.tx_hash).collect();
    WriteOp::PruneTxs {
        block_hash: chain_block.block_hash,
        first_position: u32::try_from(first_position).unwrap(),
        listed: listed.clone(),
        entries,
        bodies: listed,
    }
}

/// What the pass leaves of `chain_block` when it stops before `first_position`.
pub(crate) fn leftover_from(chain_block: &ChainBlock, first_position: usize) -> PruneLeftover {
    PruneLeftover {
        block_hash: chain_block.block_hash,
        first_position: u32::try_from(first_position).unwrap(),
        listed: chain_block.entries[first_position..].to_vec(),
    }
}

/// The two writes that prune `chain_block`, the block at height 1, in pieces: the first takes
/// its list, its undo record and its first transaction, stores what is left and moves both
/// floors to height 2, and the second takes the rest.
pub(crate) fn pieces_of(chain_block: &ChainBlock) -> [Vec<WriteOp>; 2] {
    [
        vec![
            WriteOp::PruneBlock {
                block_hash: chain_block.block_hash,
                undo: true,
                list: true,
            },
            prune_txs_between(chain_block, 0, 1),
            WriteOp::SetPruneLeftover {
                leftover: Some(leftover_from(chain_block, 1)),
            },
            WriteOp::SetPruneFloors {
                floors: floors(2, 2),
            },
        ],
        vec![
            prune_txs_from(chain_block, 1),
            WriteOp::SetPruneLeftover { leftover: None },
        ],
    ]
}

/// A copy of the file of the database `directory` holds open: the file a killed process
/// leaves.
fn killed_copy(directory: &TempDir) -> TempDir {
    let database_name = RedbStorage::ENGINE.database_name();
    let copy = TempDir::new().unwrap();
    std::fs::copy(
        directory.path().join(database_name),
        copy.path().join(database_name),
    )
    .unwrap();
    copy
}

/// The `chain_meta` row of `key`, as the database holds it.
fn chain_meta_row(storage: &impl TestStorage, key: &str) -> Option<Vec<u8>> {
    storage
        .table_rows(CHAIN_META.name())
        .into_iter()
        .find_map(|(row_key, row)| (row_key == key.as_bytes()).then_some(row))
}

fn prune_floors_start_at_height_one_and_the_last_written_outlive_a_reopen<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    assert_eq!(on_disk.prune_floors(), floors(1, 1));
    assert_eq!(on_disk.prune_floors(), MemoryStorage::new().prune_floors());

    on_disk.write(vec![WriteOp::SetPruneFloors {
        floors: floors(7, 3),
    }]);
    assert_eq!(on_disk.prune_floors(), floors(7, 3));
    on_disk.write(vec![WriteOp::SetPruneFloors {
        floors: floors(u64::MAX, 0x0102),
    }]);
    drop(on_disk);

    let reopened = open::<S>(&directory);
    assert_eq!(reopened.prune_floors(), floors(u64::MAX, 0x0102));
    // The row: the two heights as heights encode, the undo records' first.
    assert_eq!(
        chain_meta_row(&reopened, PRUNE_FLOORS_KEY),
        Some(
            [
                [0xff; 8].as_slice(),
                [0x02, 0x01, 0, 0, 0, 0, 0, 0].as_slice()
            ]
            .concat()
        )
    );
}

fn the_prune_leftover_is_absent_until_written_and_the_last_written_outlives_a_reopen<
    S: TestStorage,
>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    assert_eq!(on_disk.prune_leftover(), None);
    assert_eq!(MemoryStorage::new().prune_leftover(), None);

    let entries = [transaction(1, 0), transaction(2, 0)]
        .each_ref()
        .map(listed_entry);
    let leftover = PruneLeftover {
        block_hash: BlockHash::from([0xb1; 32]),
        first_position: 0x0102,
        listed: entries.to_vec(),
    };
    on_disk.write(vec![WriteOp::SetPruneLeftover {
        leftover: Some(PruneLeftover {
            first_position: 1,
            ..leftover.clone()
        }),
    }]);
    on_disk.write(vec![WriteOp::SetPruneLeftover {
        leftover: Some(leftover.clone()),
    }]);
    assert_eq!(on_disk.prune_leftover(), Some(leftover.clone()));
    drop(on_disk);

    let mut reopened = open::<S>(&directory);
    assert_eq!(reopened.prune_leftover(), Some(leftover));
    // The row: the block, the first position, the count, and each entry as a block's list
    // holds one, its hash and then its keys.
    let [first, second] = entries.each_ref().map(Encode::encode);
    assert_eq!(first[..32], *entries[0].tx_hash.as_bytes());
    assert_eq!(
        chain_meta_row(&reopened, PRUNE_LEFTOVER_KEY),
        Some(
            [
                [0xb1; 32].as_slice(),
                [0x02, 0x01, 0, 0].as_slice(),
                [2, 0, 0, 0].as_slice(),
                first.as_slice(),
                second.as_slice(),
            ]
            .concat()
        )
    );
    // Writing none deletes the row.
    reopened.write(vec![WriteOp::SetPruneLeftover { leftover: None }]);
    assert_eq!(reopened.prune_leftover(), None);
    assert_eq!(chain_meta_row(&reopened, PRUNE_LEFTOVER_KEY), None);
}

/// A pruned block loses its list, its undo record and its index entries. Of its transactions,
/// one no other block lists loses its body and its entry, a proven one too; one another stored
/// block lists with the same keys keeps both; and one another block lists with other keys
/// loses its entry and keeps its body, which the other copy reads.
fn a_pruned_block_reads_as_absent_and_what_another_block_lists_stays<S: TestStorage>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<S>(2, 3);
    let [genesis, first, second] = blocks.as_slice() else {
        panic!("genesis and two blocks");
    };
    let [proven_entry, shared_entry, copied_entry] = first.entries.as_slice() else {
        panic!("three transactions");
    };
    let (shared, copied) = (transaction(1, 1), transaction(2, 1));
    // The first block's first transaction is held with the mark of a proof. A stored sibling
    // of the block lists its second with the same keys, and its third signed by other keys.
    let other_copy = copy_of(&copied, 9, 9);
    let other_entry = listed_entry(&other_copy);
    let (sibling_hash, sibling) = block(genesis.block_hash, 1, 1);
    on_disk.write(vec![
        WriteOp::MarkProven {
            entry: proven_entry.clone(),
            after: genesis.block_hash,
        },
        WriteOp::PutBlock {
            block_hash: sibling_hash,
            stored: sibling,
            aux_pow: None,
            transactions: vec![
                BlockTx::Stored(shared_entry.clone()),
                signed_tx(other_copy.clone()),
            ],
        },
    ]);
    assert_eq!(on_disk.proven_by(proven_entry), Some(genesis.block_hash));
    assert_eq!(other_entry.tx_hash, copied_entry.tx_hash);

    // The pass, with a retention of the head alone, reads from the file that the first block
    // goes whole but for what its sibling lists: the second transaction, and the body of the
    // third.
    let plan = prune_plan(&on_disk, &Retention::pruned(1), Height(2), usize::MAX);
    assert_eq!(
        plan.ops,
        vec![
            WriteOp::PruneBlock {
                block_hash: first.block_hash,
                undo: true,
                list: true,
            },
            WriteOp::PruneTxs {
                block_hash: first.block_hash,
                first_position: 0,
                listed: first.tx_hashes(),
                entries: vec![proven_entry.clone(), copied_entry.clone()],
                bodies: vec![proven_entry.tx_hash],
            },
            WriteOp::SetPruneFloors {
                floors: floors(2, 2)
            },
        ]
    );
    assert_eq!((plan.num_blocks, plan.num_txs, plan.lag_blocks), (1, 1, 0));
    on_disk.write(plan.ops);

    assert_eq!(on_disk.prune_floors(), floors(2, 2));
    // Every row of the proven transaction is gone, the mark too.
    assert_eq!(tx_contents(&on_disk, proven_entry), no_rows(proven_entry));
    // The shared one keeps its rows and the index entry of the block that still lists it.
    assert_eq!(
        tx_contents(&on_disk, shared_entry),
        TxContents {
            tx_hash: shared_entry.tx_hash,
            row: Some(shared.clone()),
            body: Some(shared.body.clone()),
            held: true,
            blocks_including: vec![(sibling_hash, 0)],
            proven_by: None,
            listed_copy: Some(shared.clone()),
        }
    );
    // The copy of the pruned block is gone, and the body stays for the sibling's copy.
    assert_eq!(
        tx_contents(&on_disk, copied_entry),
        TxContents {
            tx_hash: copied_entry.tx_hash,
            row: Some(other_copy.clone()),
            body: Some(copied.body.clone()),
            held: true,
            blocks_including: vec![(sibling_hash, 1)],
            proven_by: None,
            listed_copy: None,
        }
    );
    assert!(!on_disk.has_entry(copied_entry));
    assert_eq!(on_disk.listed_tx(&other_entry), Some(other_copy.clone()));
    assert_eq!(
        on_disk.listed_bodies(&[proven_entry, shared_entry, copied_entry, &other_entry]),
        vec![None, Some(shared.body.clone()), None, Some(copied.body)]
    );
    // The block keeps its header and its place in the chain, and loses its list and undo
    // record.
    assert_eq!(on_disk.block_txs(first.block_hash), None);
    assert_eq!(on_disk.block_undo(first.block_hash), None);
    assert_eq!(on_disk.header(first.block_hash).unwrap().height, Height(1));
    assert_eq!(on_disk.main_chain_at(Height(1)), Some(first.block_hash));
    assert_eq!(
        on_disk.block_copies(sibling_hash),
        Some(vec![shared, other_copy])
    );
    // The block above the cut-off keeps everything.
    assert_eq!(
        on_disk.block_txs(second.block_hash),
        Some(second.entries.clone())
    );
    assert_eq!(on_disk.block_undo(second.block_hash), Some(block_undo(2)));
    assert_eq!(
        on_disk.block_copies(second.block_hash),
        Some(vec![
            transaction(0, 2),
            transaction(1, 2),
            transaction(2, 2)
        ])
    );
}

fn pruning_rows_that_are_not_there_changes_nothing<S: TestStorage>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<S>(1, 2);
    let first = &blocks[1];
    let never_held = listed_entry(&transaction(0xee, 9));
    let entries = [first.entries.clone(), vec![never_held.clone()]].concat();
    let block_hashes = [blocks[0].block_hash, first.block_hash];
    let before = prunable_reads(&on_disk, &entries, &block_hashes);
    assert_eq!(
        before.txs.iter().map(|tx| tx.held).collect::<Vec<_>>(),
        vec![true, true, false]
    );

    // A block the database never held, listing a transaction it never held and, at a position
    // it does not have there, one it holds.
    on_disk.write(vec![
        WriteOp::PruneBlock {
            block_hash: BlockHash::from([0xdd; 32]),
            undo: true,
            list: true,
        },
        WriteOp::PruneTxs {
            block_hash: BlockHash::from([0xdd; 32]),
            first_position: 0,
            listed: vec![never_held.tx_hash, entries[0].tx_hash],
            entries: vec![never_held.clone()],
            bodies: vec![never_held.tx_hash],
        },
    ]);
    // A block it holds, of which the ops ask for nothing, and whose first transaction they
    // list at the position of its second.
    on_disk.write(vec![
        WriteOp::PruneBlock {
            block_hash: first.block_hash,
            undo: false,
            list: false,
        },
        WriteOp::PruneTxs {
            block_hash: first.block_hash,
            first_position: 1,
            listed: vec![entries[0].tx_hash],
            entries: vec![],
            bodies: vec![],
        },
    ]);
    assert_eq!(prunable_reads(&on_disk, &entries, &block_hashes), before);

    // Pruning a block twice is pruning it once.
    on_disk.write(prune_whole_block(first));
    let pruned = prunable_reads(&on_disk, &entries, &block_hashes);
    // Genesis keeps its list, and never had an undo record.
    assert_eq!(pruned.block_tx_lists[1], None);
    assert_eq!(pruned.block_tx_lists[0], before.block_tx_lists[0]);
    assert_eq!(before.block_undos, vec![None, Some(block_undo(1))]);
    assert_eq!(pruned.block_undos, vec![None, None]);
    assert_eq!(pruned.txs, entries.iter().map(no_rows).collect::<Vec<_>>());
    on_disk.write(prune_whole_block(first));
    assert_eq!(prunable_reads(&on_disk, &entries, &block_hashes), pruned);
    assert_eq!(pruned.prune_floors, floors(1, 1));
    assert_eq!(pruned.prune_leftover, None);
}

/// A block goes in pieces: the first write takes its list, its undo record and its first
/// transaction and stores what is left, and the second, of a later open, takes the rest. The
/// database then holds the same rows as one the block was pruned from in a single write, and
/// reads as the memory storage does after each piece.
fn a_block_pruned_in_two_pieces_reads_as_one_pruned_whole<S: TestStorage>() {
    let (directory, mut in_pieces, blocks) = stored_chain::<S>(1, 3);
    let (_whole_directory, mut whole, _) = stored_chain::<S>(1, 3);
    let mut in_memory = MemoryStorage::new();
    extend_chain(&mut in_memory, &mut Vec::new(), 2, 3);
    let first = &blocks[1];
    let block_hashes = [blocks[0].block_hash, first.block_hash];
    let moved_floors = WriteOp::SetPruneFloors {
        floors: floors(2, 2),
    };

    let [first_piece, second_piece] = pieces_of(first);
    in_pieces.write(first_piece.clone());
    in_memory.write(first_piece);
    drop(in_pieces);
    let mut in_pieces = open::<S>(&directory);
    let half = prunable_reads(&in_pieces, &first.entries, &block_hashes);
    assert_eq!(
        half,
        prunable_reads(&in_memory, &first.entries, &block_hashes)
    );
    // The block reads as pruned, and the transactions left are whole, each still in the
    // block at its position.
    assert_eq!(half.block_tx_lists[1], None);
    assert_eq!(half.block_undos[1], None);
    assert_eq!(half.prune_floors, floors(2, 2));
    assert_eq!(half.prune_leftover, Some(leftover_from(first, 1)));
    assert_eq!(
        half.txs
            .iter()
            .map(|tx| (tx.listed_copy.clone(), tx.blocks_including.clone()))
            .collect::<Vec<_>>(),
        vec![
            (None, vec![]),
            (Some(transaction(1, 1)), vec![(first.block_hash, 1)]),
            (Some(transaction(2, 1)), vec![(first.block_hash, 2)]),
        ]
    );
    assert_eq!(half.txs[0], no_rows(&first.entries[0]));

    in_pieces.write(second_piece.clone());
    in_memory.write(second_piece);
    whole.write([prune_whole_block(first), vec![moved_floors]].concat());
    let pruned = prunable_reads(&in_pieces, &first.entries, &block_hashes);
    assert_eq!(
        pruned.txs,
        first.entries.iter().map(no_rows).collect::<Vec<_>>()
    );
    assert_eq!(pruned.prune_leftover, None);
    assert_eq!(
        pruned,
        prunable_reads(&in_memory, &first.entries, &block_hashes)
    );
    assert_eq!(every_row(&in_pieces), every_row(&whole));
}

#[test]
fn a_pruning_write_is_synced_only_with_a_block_it_is_written_with() {
    let (_directory, _on_disk, blocks) = stored_chain::<RedbStorage>(1, 1);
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
    let (directory, mut on_disk, mut blocks) = stored_chain::<RedbStorage>(2, 2);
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
        prunable_reads(&open::<RedbStorage>(&killed), &entries, &block_hashes),
        unpruned
    );

    // The next block connects, which is synced, and with it the piece before: a kill now
    // leaves the leftover with exactly the rows it names.
    let (third, ops) = next_block_ops(blocks.last(), 2);
    on_disk.write(ops);
    blocks.push(third);
    let killed = killed_copy(&directory);
    let half = prunable_reads(&open::<RedbStorage>(&killed), &entries, &block_hashes);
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
        prunable_reads(&open::<RedbStorage>(&killed), &entries, &block_hashes),
        expected
    );
}

fn the_durations_of_the_writes_that_connect_a_block_are_counted_and_of_no_other<S: TestStorage>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<S>(&directory);
    let connect_write_durations = on_disk.connect_write_durations();
    assert_eq!(connect_write_durations.snapshot().count(), 0);

    // Genesis and two blocks: three writes that connect a block.
    let mut blocks = Vec::new();
    extend_chain(&mut on_disk, &mut blocks, 3, 1);
    // Writes that connect no block: a peer's score, and a pruning batch.
    on_disk.write(vec![WriteOp::PutScore {
        ip: "10.0.0.1".parse().unwrap(),
        score: 1,
    }]);
    let mut prune_ops = prune_whole_block(&blocks[1]);
    prune_ops.push(WriteOp::SetPruneFloors {
        floors: floors(2, 2),
    });
    on_disk.write(prune_ops);
    assert_eq!(connect_write_durations.snapshot().count(), 3);

    let (_, ops) = next_block_ops(blocks.last(), 1);
    on_disk.write(ops);
    assert_eq!(connect_write_durations.snapshot().count(), 4);
}

fn a_plan_over_a_thousand_transactions_prunes_them_on_disk<S: TestStorage>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<S>(64, 16);
    let plan = prune_plan(&on_disk, &Retention::pruned(1), Height(64), usize::MAX);
    assert_eq!(
        (plan.num_blocks, plan.num_txs, plan.lag_blocks),
        (63, 1_008, 0)
    );
    on_disk.write(plan.ops);

    assert_eq!(on_disk.prune_floors(), floors(64, 64));
    let bodies_of = |chain_block: &ChainBlock| {
        on_disk.listed_bodies(&chain_block.entries.iter().collect::<Vec<_>>())
    };
    assert_eq!(bodies_of(&blocks[63]), vec![None; 16]);
    assert_eq!(bodies_of(&blocks[64]).iter().flatten().count(), 16);
}

/// What follows the connection of a generated block.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PruningAfter {
    Nothing,
    /// A batch of at most this many transactions.
    Batch(usize),
    /// Everything that may go.
    Everything,
}

/// A generated block of a chain.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GeneratedChainBlock {
    num_txs: u8,
    /// How many of the block's first transactions are held with the mark of a proof.
    num_proven: u8,
    /// With `Some`, a sibling of the block is stored, which lists this many of the block's
    /// first transactions: those at an even position with the block's keys, and its own copy
    /// of each of the others, signed by other keys.
    num_shared: Option<u8>,
    pub(crate) pruning_after: PruningAfter,
}

pub(crate) fn generated_chain_block()
-> impl proptest::strategy::Strategy<Value = GeneratedChainBlock> {
    (0..=3u8).prop_flat_map(|num_txs| {
        (
            0..=num_txs,
            proptest::option::weighted(0.4, 0..=num_txs),
            prop_oneof![
                2 => Just(PruningAfter::Nothing),
                2 => (0..6usize).prop_map(PruningAfter::Batch),
                1 => Just(PruningAfter::Everything),
            ],
        )
            .prop_map(
                move |(num_proven, num_shared, pruning_after)| GeneratedChainBlock {
                    num_txs,
                    num_proven,
                    num_shared,
                    pruning_after,
                },
            )
    })
}

/// The block `generated` asks for after `parent`, its sibling if it has one, and the write
/// that connects the block.
pub(crate) fn generated_connect(
    parent: Option<&ChainBlock>,
    generated: GeneratedChainBlock,
) -> (ChainBlock, Option<ChainBlock>, Vec<WriteOp>) {
    let (chain_block, mut ops) = next_block_ops(parent, generated.num_txs);
    let height = chain_block.height.0;
    ops.extend(
        chain_block.entries[..usize::from(generated.num_proven)]
            .iter()
            .map(|entry| WriteOp::MarkProven {
                entry: entry.clone(),
                after: chain_block.block_hash,
            }),
    );
    let Some(num_shared) = generated.num_shared else {
        return (chain_block, None, ops);
    };
    let parent_hash = parent.map_or_else(BlockHash::default, |parent| parent.block_hash);
    let (sibling_hash, sibling) = block(parent_hash, height, 1);
    let transactions: Vec<BlockTx> = (0..num_shared)
        .map(|sender| {
            if sender % 2 == 0 {
                BlockTx::Stored(chain_block.entries[usize::from(sender)].clone())
            } else {
                signed_tx(copy_of(&transaction(sender, height), 9, 9))
            }
        })
        .collect();
    let sibling_block = ChainBlock {
        block_hash: sibling_hash,
        height: chain_block.height,
        entries: transactions
            .iter()
            .map(|transaction| transaction.clone().into_parts().0)
            .collect(),
    };
    ops.push(WriteOp::PutBlock {
        block_hash: sibling_hash,
        stored: sibling,
        aux_pow: None,
        transactions,
    });
    (chain_block, Some(sibling_block), ops)
}

/// The blocks and the entries of the store the generated pruning ops are over, and the write
/// that stores them. Two blocks at one height: each has a transaction of its own, both list
/// one with the same keys, which is held with the mark of a proof, and each lists its own copy
/// of one more, signed by other keys than the other's. Then an empty block, and a block and an
/// entry that are not stored.
pub(crate) fn prunable_store() -> ([BlockHash; 4], [TxListEntry; 6], Vec<WriteOp>) {
    let (genesis_hash, _) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let (sibling_hash, sibling) = block(genesis_hash, 1, 1);
    let (second_hash, second) = block(first_hash, 2, 0);
    let own = transaction(0, 1);
    let shared = transaction(1, 1);
    let of_sibling = transaction(2, 1);
    let first_copy = transaction(3, 1);
    let sibling_copy = copy_of(&first_copy, 9, 9);
    let never_held = transaction(0xee, 9);
    let entries = [
        &own,
        &shared,
        &of_sibling,
        &first_copy,
        &sibling_copy,
        &never_held,
    ]
    .map(listed_entry);
    let shared_entry = entries[1].clone();
    let ops = vec![
        WriteOp::PutBlock {
            block_hash: first_hash,
            stored: first,
            aux_pow: None,
            transactions: vec![signed_tx(own), signed_tx(shared), signed_tx(first_copy)],
        },
        WriteOp::PutBlock {
            block_hash: sibling_hash,
            stored: sibling,
            aux_pow: None,
            transactions: vec![
                BlockTx::Stored(shared_entry.clone()),
                signed_tx(of_sibling),
                signed_tx(sibling_copy),
            ],
        },
        WriteOp::MarkProven {
            entry: shared_entry,
            after: genesis_hash,
        },
        WriteOp::PutBlock {
            block_hash: second_hash,
            stored: second,
            aux_pow: None,
            transactions: vec![],
        },
        WriteOp::PutBlockUndo {
            block_hash: first_hash,
            undo: block_undo(1),
        },
        WriteOp::PutBlockUndo {
            block_hash: second_hash,
            undo: block_undo(2),
        },
    ];
    (
        [
            first_hash,
            sibling_hash,
            second_hash,
            BlockHash::from([0xdd; 32]),
        ],
        entries,
        ops,
    )
}

/// A pruning op over the blocks and entries of [`prunable_store`]: any block, with or without
/// its list and its undo record, and any transactions at any position, whether or not they
/// are the block's. As in every write of the pass, a body goes only in an op that takes every
/// entry of its transaction: an entry without its body cannot be read.
pub(crate) fn generated_prune_op() -> impl proptest::strategy::Strategy<Value = WriteOp> {
    let (block_hashes, stored_entries, _) = prunable_store();
    let any_block = move || proptest::sample::select(block_hashes.to_vec());
    let selectable = stored_entries.clone();
    let some_entries =
        move || proptest::collection::vec(proptest::sample::select(selectable.to_vec()), 0..4);
    prop_oneof![
        2 => (any_block(), any::<bool>(), any::<bool>()).prop_map(|(block_hash, undo, list)| {
            WriteOp::PruneBlock {
                block_hash,
                undo,
                list,
            }
        }),
        4 => (any_block(), 0..3u32, some_entries(), some_entries(), any::<bool>()).prop_map(
            move |(block_hash, first_position, listed, entries, with_bodies)| {
                let bodies: HashSet<TxHash> = entries
                    .iter()
                    .map(|entry| entry.tx_hash)
                    .filter(|tx_hash| {
                        with_bodies
                            && stored_entries
                                .iter()
                                .filter(|stored| stored.tx_hash == *tx_hash)
                                .all(|stored| entries.contains(stored))
                    })
                    .collect();
                WriteOp::PruneTxs {
                    block_hash,
                    first_position,
                    listed: listed.iter().map(|entry| entry.tx_hash).collect(),
                    entries,
                    bodies: bodies.into_iter().collect(),
                }
            }
        ),
        1 => (any::<u64>(), any::<u64>()).prop_map(|(undo, bodies)| WriteOp::SetPruneFloors {
            floors: floors(undo, bodies),
        }),
        1 => proptest::option::of((any_block(), any::<u32>(), some_entries())).prop_map(
            |leftover| WriteOp::SetPruneLeftover {
                leftover: leftover.map(|(block_hash, first_position, listed)| PruneLeftover {
                    block_hash,
                    first_position,
                    listed,
                }),
            }
        ),
    ]
}
