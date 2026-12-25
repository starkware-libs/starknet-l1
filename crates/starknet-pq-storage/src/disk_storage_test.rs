use std::collections::HashSet;
use std::env;
use std::os::unix::process::ExitStatusExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;
use std::thread;
use std::time::Duration;

use proptest::prelude::*;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_ledger_core::transaction::{Transfer, Transfers};
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Amount, Authorization, BLOCK_GAS_LIMIT, BoundedVec, ChainId, Delay,
    DelayParams, Digest, FeeParams, GasAmount, GasPrice, LogicalKey, Nonce, PublicKey, RoleLists,
    SchemeSet, Signature, SignatureScheme, TransactionVersion, Triplet, TripletIndex,
};
use starknet_pq_p2p::authorization_record::{AuthorizationRecord, KeyBits, SignerKeys};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::chain::{ChainIndex, ChainRecoveryError};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::config::{GenesisParams, NodeConfig};
use starknet_pq_p2p::executor::{AppliedBlock, Executor, SignedBody, StateFailure};
use starknet_pq_p2p::message::{Handshake, Message, TxsReply};
use starknet_pq_p2p::node::{Action as NodeAction, Node};
use starknet_pq_p2p::peer::Direction;
use starknet_pq_p2p::pool::PoolLimits;
use starknet_pq_p2p::proven_range::ProvenRange;
use starknet_pq_p2p::pruning::{PruneBatchTxs, prune_plan};
use starknet_pq_p2p::release_outcome::{
    FinalRelease, ReleaseEffect, ReleaseListEntry, ReleaseOutcome, release_commitment,
};
use starknet_pq_p2p::retention::{BlocksKept, Retention};
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{BlockStatus, BlockTx, MemoryStorage};
use starknet_pq_p2p::transfer_status::{TransferEffect, TransferStatusEntry};
use starknet_pq_p2p::tx_execution::{ExecutionParams, Signers, TxFailure};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::units::{ConnectionNonce, PeerId, ProtocolVersion};
use starknet_pq_p2p::upgrades::{Upgrade, Upgrades};
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::compact_target::CompactTarget;
use starknet_pq_pow::work::Work;
use tempfile::TempDir;

use super::*;
use crate::disk_storage::disk_storage_test_support::{TableRows, every_row, on_every_engine, open};
use crate::generated_state_rows::{
    GENERATED_KEY_PARTS, account_policy_state, configured, generated_account_policy_state,
    generated_queue_key, generated_queued_transfer, generated_watcher, queue_key, queued_transfer,
};
use crate::redb_database::RedbDatabase;
use crate::rocks_database::RocksDatabase;
use crate::table_names::{ACCOUNTS, TX_BODIES};

// The tests of a storage on disk that run on every engine.
on_every_engine! {
    numbers_in_keys_are_big_endian_so_heights_are_read_in_order,
    the_rows_of_a_hash_are_those_of_no_neighbor,
    a_write_that_panics_midway_changes_nothing,
    a_disconnection_from_above_the_last_height_is_refused_and_changes_nothing,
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
    #[should_panic(expected = "every stored block has its listed entries")]
    the_proof_of_an_entry_that_is_not_stored_is_refused,
    #[should_panic(expected = "every stored block has its listed entries")]
    the_copy_of_an_entry_that_is_not_stored_is_refused,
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
    transfers_released_then_reverted_read_back_as_from_the_memory_storage,
    test_watcher_undo_restores_a_full_history_after_pruning_and_reopen,
    prune_floors_start_at_height_one_and_the_last_written_outlive_a_reopen,
    the_prune_leftover_is_absent_until_written_and_the_last_written_outlives_a_reopen,
    a_pruned_block_reads_as_absent_and_what_another_block_lists_stays,
    pruning_rows_that_are_not_there_changes_nothing,
    a_block_pruned_in_two_pieces_reads_as_one_pruned_whole,
    a_plan_over_a_thousand_transactions_prunes_them_on_disk,
    the_durations_of_the_writes_that_connect_a_block_are_counted_and_of_no_other,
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

fn listed_entry(transaction: &Transaction) -> TxListEntry {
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
pub(crate) struct TxContents {
    tx_hash: TxHash,
    row: Option<Transaction>,
    body: Option<TxBody>,
    pub(crate) held: bool,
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
struct Contents {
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

pub(crate) fn assert_same_contents(
    on_disk: &DiskStorage<impl Database>,
    in_memory: &MemoryStorage,
) {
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
        .table_rows(TX_BODIES)
        .into_iter()
        .map(|(hash, _)| TxHash::from(<[u8; 32]>::try_from(hash).unwrap()))
        .collect();
    assert_eq!(hashes, expected_hashes);
    assert_eq!(on_disk.table_rows(TXS).len(), hashes.len());
}

fn contents(storage: &impl Storage) -> Contents {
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
struct ProvenContents {
    ranges: Vec<Option<ProvenRange>>,
    block_records: Vec<Option<Vec<AuthorizationRecord>>>,
    checkpoint_heights: Vec<Height>,
    checkpoints: Vec<Option<ChainProof>>,
    chain_proof: Option<ChainProof>,
}

fn proven_contents(storage: &impl Storage) -> ProvenContents {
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

fn the_proven_chain_reads_back_as_from_the_memory_storage_and_outlives_a_reopen<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    {
        let mut on_disk = open::<D>(&directory);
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
    let reopened = open::<D>(&directory);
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

fn a_new_database_is_empty<D: Database>() {
    let directory = TempDir::new().unwrap();
    assert_same_contents(&open::<D>(&directory), &MemoryStorage::new());
}

fn test_block_bodies_read_effects_by_inclusion_and_keep_missing_slots<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<D>(&directory);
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

fn every_write_reads_back_as_from_the_memory_storage<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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

fn transactions_read_in_one_go_are_those_read_one_by_one_in_order<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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
fn copy_of(payment: &Transaction, signer: u8, signature: u8) -> Transaction {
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
        protocol_version: ProtocolVersion::V1,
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

fn test_a_node_serves_both_listed_copies_across_a_chain_switch_and_reopen<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = node(open::<D>(&directory)).into_storage();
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
    let check = |disk: DiskStorage<D>, head| {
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
    check(open::<D>(&directory), second_hash);
}

fn test_forks_listing_the_same_keys_share_one_body_and_the_first_authorization<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<D>(&directory);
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
        disk.table_rows(TXS),
        vec![(key.to_vec(), payment.authorization.encode())]
    );
    assert_eq!(
        disk.table_rows(TX_BODIES),
        vec![(entry.tx_hash.as_bytes().to_vec(), payment.body.encode())]
    );
    for hash in [first_hash, second_hash] {
        assert_eq!(disk.block_copies(hash), Some(vec![payment.clone()]));
    }
}

fn test_a_mark_replaces_only_its_listed_signatures<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<D>(&directory);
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
    let disk = open::<D>(&directory);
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

fn test_an_existing_body_cannot_supply_a_missing_entry<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<D>(&directory);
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

fn test_even_a_proven_entry_requires_a_stored_body<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut disk = open::<D>(&directory);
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
    disk.remove_row(TX_BODIES, tx_hash.as_bytes());
    disk.block_copies(hash);
}

fn the_proof_of_an_entry_that_is_not_stored_is_refused<D: Database>() {
    let directory = TempDir::new().unwrap();
    open::<D>(&directory).required_proof(&listed_entry(&transaction(1, 0)));
}

fn the_copy_of_an_entry_that_is_not_stored_is_refused<D: Database>() {
    let directory = TempDir::new().unwrap();
    open::<D>(&directory).stored_copy(&listed_entry(&transaction(1, 0)));
}

fn recovery_rejects_a_missing_height_and_a_mismatched_head<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<D>(&directory);
    for ops in writes() {
        storage.write(ops);
        if storage.head().unwrap().height == Height(2) {
            break;
        }
    }
    let head = storage.head().unwrap();
    assert_eq!(head.height, Height(2));
    storage.remove_row(MAIN_CHAIN, &1_u64.to_be_bytes());
    drop(storage);

    let mut storage = open::<D>(&directory);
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

fn a_reopened_database_holds_every_write<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    for ops in writes() {
        let mut on_disk = open::<D>(&directory);
        on_disk.write(ops.clone());
        in_memory.write(ops);
        drop(on_disk);
        assert_same_contents(&open::<D>(&directory), &in_memory);
    }
}

fn a_write_is_applied_in_order<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<D>(&directory);
    let ip = "10.0.0.1".parse().unwrap();
    storage.write(vec![
        WriteOp::PutScore { ip, score: 1 },
        WriteOp::PutScore { ip, score: 2 },
    ]);
    assert_eq!(storage.peer_scores(), vec![(ip, 2)]);
}

fn an_aux_pow_is_stored_with_its_block_and_outlives_a_reopen<D: Database>() {
    let directory = TempDir::new().unwrap();
    let (genesis_hash, genesis) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let mut storage = open::<D>(&directory);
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
    let check = |storage: &DiskStorage<D>| {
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
    check(&open::<D>(&directory));
}

fn a_database_stays_bound_to_the_network_params_it_was_first_given<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<D>(&directory);
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    let other = OtherNetwork {
        stored: b"network 1".to_vec(),
    };
    assert_eq!(storage.bind_to_network(b"network 2"), Err(other.clone()));
    drop(storage);
    // Across opens too, and a refused call did not replace what is stored.
    let mut reopened = open::<D>(&directory);
    assert_eq!(reopened.bind_to_network(b"network 2"), Err(other));
    assert_eq!(reopened.bind_to_network(b"network 1"), Ok(()));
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
fn state_tables(storage: &DiskStorage<impl Database>) -> [TableRows; 5] {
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
    on_disk: &DiskStorage<impl Database>,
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

/// Applies a block of `txs` to the state `on_disk` holds. The `gas_used` of `header` is a function of
/// that state: a first attempt names it, unless a transaction fails or it is right already.
fn apply_generated_block(
    executor: &mut Executor,
    on_disk: &impl StateStorage,
    mut header: BlockHeader,
    txs: &[(TxBody, Signers)],
) -> Result<(BlockHeader, AppliedBlock), StateFailure> {
    let rules = FixedTargetRules {
        target: CompactTarget::EASIEST,
        reward: Amount(1_000),
    };
    let params = ExecutionParams {
        chain_id: ChainId::DEVNET,
        signature_schemes: SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        unsafe_schemes: &[],
        fee_params: FeeParams::new(GasPrice(1), GasPrice(1_000)).unwrap(),
        delay_params: DelayParams::new(BLOCK_GAS_LIMIT).unwrap(),
    };
    let signed: Vec<SignedBody<'_>> = txs
        .iter()
        .map(|(body, signers)| SignedBody { body, signers })
        .collect();
    let mut apply = |header: &BlockHeader| {
        executor.apply_block(on_disk, &rules, &params, BLOCK_GAS_LIMIT, header, &signed)
    };
    let mut outcome = apply(&header);
    if let Err(StateFailure::GasMismatch { found, .. }) = outcome {
        header.gas_used = found;
        outcome = apply(&header);
    }
    outcome.map(|applied_block| (header, applied_block))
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
fn test_all_stored_forks_keep_their_listed_entries<D: Database>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        steps in proptest::collection::vec((0u8..3, 0u8..3, any::<bool>(), any::<bool>()), 2..9),
    )| {
        let directory = TempDir::new().unwrap();
        let mut disk = open::<D>(&directory);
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
fn any_writes_of_state_rows_and_undo_records_read_back_as_from_the_memory_storage<D: Database>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        writes in proptest::collection::vec(
            proptest::collection::vec(generated_state_op(), 1..6),
            1..6,
        ),
    )| {
        let directory = TempDir::new().unwrap();
        let mut on_disk = open::<D>(&directory);
        let mut in_memory = MemoryStorage::new();
        let block_hashes: Vec<BlockHash> =
            (0..NUM_GENERATED_BLOCKS).map(generated_block_hash).collect();
        for ops in writes {
            on_disk.write(ops.clone());
            in_memory.write(ops);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
        drop(on_disk);
        assert_same_state_and_undo_records(&open::<D>(&directory), &in_memory, &block_hashes);
    });
}

/// Undo, on disk: generated blocks are applied to the state the database holds and reverted
/// newest first from the undo records it holds. After each revert the `accounts` table is
/// byte for byte what it was before the block, and at every step the database reads as the
/// memory storage given the same writes.
fn blocks_applied_then_reverted_leave_the_accounts_table_byte_for_byte_as_it_was<D: Database>() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        others_funded in proptest::collection::vec(
            proptest::prelude::any::<bool>(),
            usize::from(NUM_GENERATED_ACCOUNTS - 1),
        ),
        later_blocks in proptest::collection::vec(
            (
                0..NUM_GENERATED_ACCOUNTS,
                proptest::collection::vec(
                    (0..NUM_GENERATED_ACCOUNTS, 0..NUM_GENERATED_ACCOUNTS, 1u128..1_000)
                        .prop_filter("a payment to oneself is invalid", |(sender, recipient, _)| {
                            sender != recipient
                        }),
                    0..4,
                ),
            ),
            0..4,
        ),
    )| {
        // The first block is valid whatever is generated: the first account, always funded, pays.
        let funded = [vec![true], others_funded].concat();
        let blocks = [vec![(0, vec![(0, 1, 1)])], later_blocks].concat();
        let directory = TempDir::new().unwrap();
        let mut on_disk = open::<D>(&directory);
        let mut in_memory = MemoryStorage::new();
        // A funded account is past its first action, with the policy of its one key.
        let genesis_rows: Vec<WriteOp> = (0..NUM_GENERATED_ACCOUNTS)
            .zip(&funded)
            .filter(|(_, is_funded)| **is_funded)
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
            let bytes_at_head = on_disk.table_rows(ACCOUNTS);
            let txs = generated_txs(&executor, &on_disk, block);
            let outcome = apply_generated_block(
                &mut executor,
                &on_disk,
                BlockHeader {
                    upgrade_id: Upgrade::LAUNCH.id,
                    parent_hash,
                    // One above the last applied block: a block that fails is not on the chain.
                    height: Height(u64::try_from(applied.len()).unwrap() + 1),
                    tx_list_commitment: Digest::default(),
                    release_commitment: release_commitment(&[]),
                    gas_used: GasAmount(0),
                    reward_address: generated_address(block.0),
                    timestamp: 1_700_000_000,
                    difficulty_target: CompactTarget::EASIEST,
                },
                &txs,
            );
            let (header, applied_block) = match outcome {
                Ok(applied) => applied,
                // A sender that was not funded and earned too little: the block is invalid and
                // nothing is written.
                Err(StateFailure::Tx { index, failure: TxFailure::Balance }) => {
                    let (sender, _, _) = block.1[index];
                    proptest::prop_assert!(!funded[usize::from(sender)]);
                    continue;
                }
                Err(failure) => panic!("only an unfunded sender may fail: {failure:?}"),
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
            proptest::prop_assert_eq!(on_disk.table_rows(ACCOUNTS), bytes_before_block);
            proptest::prop_assert_eq!(on_disk.block_undo(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_signer_keys(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_releases(header.hash()), None);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
    });
}

/// Each block releases the transfers that the block before it requested, which deletes the rows at
/// the front of the queue, and its revert writes them back there.
fn transfers_released_then_reverted_read_back_as_from_the_memory_storage<D: Database>() {
    let delay = Delay::TenMinutes;
    let sender = generated_address(0);
    let policy = AccountPolicy::new(
        BoundedVec::new(vec![LogicalKey::new(public_key(0), None).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::new(false, 1, delay).unwrap()]).unwrap(),
        BoundedVec::new(vec![Triplet::INITIAL]).unwrap(),
        None,
        BoundedVec::new(vec![]).unwrap(),
        None,
        None,
    )
    .unwrap();
    let genesis_rows: Vec<WriteOp> = [
        StateRow::Account(sender, account(1_000_000_000_000, 1)),
        StateRow::AccountPolicyState(sender, Some(configured(policy))),
    ]
    .map(WriteOp::PutStateRow)
    .into();
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
    let mut in_memory = MemoryStorage::new();
    on_disk.write(genesis_rows.clone());
    in_memory.write(genesis_rows);

    let mut executor = Executor::new(2);
    // Each block's header and the hashes it has an entry of the status index for.
    let mut applied: Vec<(BlockHeader, Vec<TxHash>)> = Vec::new();
    let mut block_hashes: Vec<BlockHash> = Vec::new();
    let mut requested: Vec<TxHash> = Vec::new();
    for index in 0..4 {
        let final_releases: Vec<FinalRelease> = requested
            .iter()
            .map(|&tx_hash| FinalRelease {
                tx_hash,
                outcome: ReleaseOutcome::Released,
            })
            .collect();
        let txs = generated_txs(&executor, &on_disk, &(1, vec![(0, 1, 500), (0, 2, 600)]));
        let header = BlockHeader {
            upgrade_id: Upgrade::LAUNCH.id,
            parent_hash: block_hashes.last().copied().unwrap_or_default(),
            height: Height(index + 1),
            tx_list_commitment: Digest::default(),
            release_commitment: release_commitment(&final_releases),
            gas_used: GasAmount(0),
            reward_address: generated_address(1),
            timestamp: 1_700_000_000 + index * delay.seconds(),
            difficulty_target: CompactTarget::EASIEST,
        };
        let (header, block) = apply_generated_block(&mut executor, &on_disk, header, &txs).unwrap();
        let released: Vec<ReleaseListEntry> = requested
            .iter()
            .map(|&tx_hash| ReleaseListEntry {
                tx_hash,
                effect: ReleaseEffect::Released,
            })
            .collect();
        assert_eq!(block.releases, released);
        let mut entries = requested;
        requested = txs
            .iter()
            .map(|(body, _)| body.tx_hash(ChainId::DEVNET))
            .collect();
        entries.extend(&requested);
        on_disk.write(block.writes.clone());
        in_memory.write(block.writes);
        block_hashes.push(header.hash());
        applied.push((header, entries));
        assert_eq!(queue_rows(&on_disk).len(), txs.len());
        assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
    }
    while let Some((header, entries)) = applied.pop() {
        let undo = on_disk.block_undo(header.hash()).unwrap();
        let ops = executor.revert(&header, undo, &entries);
        on_disk.write(ops.clone());
        in_memory.write(ops);
        assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
    }
    assert_eq!(queue_rows(&on_disk), []);
}

fn test_watcher_undo_restores_a_full_history_after_pruning_and_reopen<D: Database>() {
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
    let mut disk = open::<D>(&directory);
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
    let mut disk = open::<D>(&directory);
    assert_eq!(disk.watcher(address), next);
    let undo = disk.block_undo(block_hash).unwrap();
    disk.write(Executor::new(0).revert(&stored.header, undo, &[]));
    assert_eq!(disk.watcher(address), full);
    assert_eq!(disk.block_undo(block_hash), None);
    full.transition(Delay::Zero, 2 * window + 1).unwrap();
    disk.write(vec![WriteOp::PutStateRow(StateRow::Watcher(address, full))]);
    assert_eq!(disk.table_rows(WATCHER_HISTORY), vec![]);
}

/// A block of a stored test chain.
#[derive(Clone, Debug)]
pub(crate) struct ChainBlock {
    pub(crate) block_hash: BlockHash,
    height: Height,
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
pub(crate) fn next_block_ops(
    parent: Option<&ChainBlock>,
    num_txs: u8,
) -> (ChainBlock, Vec<WriteOp>) {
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
    pub(crate) txs: Vec<TxContents>,
    /// The bodies of the entries as a block executes them, read in one go.
    listed_bodies: Vec<Option<TxBody>>,
    /// The list of transactions of each block, `None` for a block that has none.
    pub(crate) block_tx_lists: Vec<Option<Vec<TxListEntry>>>,
    /// The undo record of each block, `None` for a block that has none.
    pub(crate) block_undos: Vec<Option<BlockUndo>>,
    /// The header of each block, which pruning leaves.
    headers: Vec<Option<StoredHeader>>,
    pub(crate) head: Option<ChainHead>,
    pub(crate) prune_floors: PruneFloors,
    pub(crate) prune_leftover: Option<PruneLeftover>,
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
pub(crate) fn no_rows(entry: &TxListEntry) -> TxContents {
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
pub(crate) fn stored_chain<D: Database>(
    num_blocks: u64,
    num_txs: u8,
) -> (TempDir, DiskStorage<D>, Vec<ChainBlock>) {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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
fn prune_txs_from(chain_block: &ChainBlock, first_position: usize) -> WriteOp {
    prune_txs_between(chain_block, first_position, chain_block.entries.len())
}

/// As [`prune_txs_from`], of the transactions from `first_position` to before `end_position`.
fn prune_txs_between(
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

/// The `chain_meta` row of `key`, as the database holds it.
fn chain_meta_row(storage: &DiskStorage<impl Database>, key: &str) -> Option<Vec<u8>> {
    storage
        .table_rows(CHAIN_META)
        .into_iter()
        .find_map(|(row_key, row)| (row_key == key.as_bytes()).then_some(row))
}

fn prune_floors_start_at_height_one_and_the_last_written_outlive_a_reopen<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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

    let reopened = open::<D>(&directory);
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
    D: Database,
>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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

    let mut reopened = open::<D>(&directory);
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
fn a_pruned_block_reads_as_absent_and_what_another_block_lists_stays<D: Database>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<D>(2, 3);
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

fn pruning_rows_that_are_not_there_changes_nothing<D: Database>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<D>(1, 2);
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
fn a_block_pruned_in_two_pieces_reads_as_one_pruned_whole<D: Database>() {
    let (directory, mut in_pieces, blocks) = stored_chain::<D>(1, 3);
    let (_whole_directory, mut whole, _) = stored_chain::<D>(1, 3);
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
    let mut in_pieces = open::<D>(&directory);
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

fn the_durations_of_the_writes_that_connect_a_block_are_counted_and_of_no_other<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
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

fn a_plan_over_a_thousand_transactions_prunes_them_on_disk<D: Database>() {
    let (_directory, mut on_disk, blocks) = stored_chain::<D>(64, 16);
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
enum PruningAfter {
    Nothing,
    /// A batch of at most this many transactions.
    Batch(usize),
    /// Everything that may go.
    Everything,
}

/// A generated block of a chain.
#[derive(Clone, Copy, Debug)]
struct GeneratedChainBlock {
    num_txs: u8,
    /// How many of the block's first transactions are held with the mark of a proof.
    num_proven: u8,
    /// With `Some`, a sibling of the block is stored, which lists this many of the block's
    /// first transactions: those at an even position with the block's keys, and its own copy
    /// of each of the others, signed by other keys.
    num_shared: Option<u8>,
    pruning_after: PruningAfter,
}

fn generated_chain_block() -> impl proptest::strategy::Strategy<Value = GeneratedChainBlock> {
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
fn generated_connect(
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
fn prunable_store() -> ([BlockHash; 4], [TxListEntry; 6], Vec<WriteOp>) {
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
    let [_, shared_entry, ..] = &entries;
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
            entry: shared_entry.clone(),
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
fn generated_prune_op() -> impl proptest::strategy::Strategy<Value = WriteOp> {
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

/// The memory storage and one storage of each engine, which take the same writes.
struct EveryStorage {
    in_memory: MemoryStorage,
    redb: DiskStorage<RedbDatabase>,
    rocks: DiskStorage<RocksDatabase>,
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
/// before they change it, in each form that can meet another, and one that deletes the rows they
/// read. Each block is this payment's own.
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
        (
            "prune",
            WriteOp::PruneTxs {
                block_hash: block(parent_hash, 1, 1).0,
                first_position: 0,
                listed: vec![tx_hash],
                entries: vec![entry],
                bodies: vec![tx_hash],
            },
        ),
    ]
}

/// Two ops in one write act as the same two in two writes, whatever each finds: every pair of
/// [`ops_on_one_entry`], on an entry that is absent, signed or proven before.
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

/// Differential: a generated chain, with transactions held with the mark of a proof and siblings
/// that list some of a block's transactions, some as copies of their own signed by other keys, is
/// pruned in batches as it grows. The pass plans the same batch from every storage, and after
/// every write the engines' databases hold the same rows and read as the memory storage does,
/// also once reopened. The last batch takes everything that may go, so every case ends at the
/// cut-offs.
#[test]
fn any_chain_pruned_as_it_grows_leaves_every_storage_the_same() {
    proptest!(ProptestConfig::with_cases(NUM_PROPERTY_CASES), |(
        generated_blocks in proptest::collection::vec(generated_chain_block(), 4..10),
        num_undo_kept in 1..=2u64,
        num_more_bodies_kept in proptest::option::weighted(0.8, 0..=2u64),
    )| {
        let bodies = num_more_bodies_kept.map_or(BlocksKept::All, |num_more| {
            BlocksKept::Newest(num_undo_kept + num_more)
        });
        let retention = Retention::new(
            bodies,
            false,
            BlocksKept::Newest(num_undo_kept),
            bodies,
            num_undo_kept,
        )
        .unwrap();
        let directory = TempDir::new().unwrap();
        let mut storages = EveryStorage::open(&directory, MemoryStorage::new());
        let mut blocks: Vec<ChainBlock> = Vec::new();
        let (mut entries, mut block_hashes) = (Vec::new(), Vec::new());
        let last = generated_blocks.len() - 1;
        for (index, generated) in generated_blocks.into_iter().enumerate() {
            let (chain_block, sibling, ops) = generated_connect(blocks.last(), generated);
            entries.extend(chain_block.entries.iter().cloned());
            block_hashes.push(chain_block.block_hash);
            if let Some(sibling) = sibling {
                block_hashes.push(sibling.block_hash);
                // The sibling's own copies: what it shares is in the block's list.
                entries.extend(
                    sibling
                        .entries
                        .into_iter()
                        .filter(|entry| !chain_block.entries.contains(entry)),
                );
            }
            let head_height = chain_block.height;
            blocks.push(chain_block);
            storages.write(ops);

            // The batch after the block, `None` for none: at most so many transactions, or
            // everything that may go, which the last block always asks for.
            let max_txs = match generated.pruning_after {
                _ if index == last => Some(usize::MAX),
                PruningAfter::Nothing => None,
                PruningAfter::Batch(max_txs) => Some(max_txs),
                PruningAfter::Everything => Some(usize::MAX),
            };
            if let Some(max_txs) = max_txs {
                let EveryStorage { in_memory, redb, rocks } = &storages;
                let plan = prune_plan(in_memory, &retention, head_height, max_txs);
                prop_assert_eq!(&prune_plan(redb, &retention, head_height, max_txs), &plan);
                prop_assert_eq!(&prune_plan(rocks, &retention, head_height, max_txs), &plan);
                storages.write(plan.ops);
            }
            storages.assert_same_prunable(&entries, &block_hashes);
        }

        // At least four blocks and at most two undo records kept: the first block's is gone.
        let head_height = blocks[last].height;
        let first_kept = |blocks_kept: BlocksKept| {
            blocks_kept.first_kept(head_height).unwrap_or(Height(1))
        };
        let expected_floors = PruneFloors {
            undo: first_kept(retention.undo()),
            bodies: first_kept(retention.bodies()),
        };
        prop_assert_eq!(expected_floors.undo, Height(head_height.0 - num_undo_kept + 1));
        let EveryStorage { in_memory, redb, rocks } = storages;
        prop_assert_eq!(in_memory.prune_floors(), expected_floors);
        prop_assert_eq!(in_memory.block_undo(blocks[1].block_hash), None);
        drop((redb, rocks));
        EveryStorage::open(&directory, in_memory).assert_same_prunable(&entries, &block_hashes);
    });
}

fn a_write_that_panics_midway_changes_nothing<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
    let mut script = writes().into_iter().chain(proven_chain_writes());
    on_disk.write(script.next().unwrap());
    let rows_before = every_row(&on_disk);
    let contents_before = contents(&on_disk);

    // Changes in every table, then an op that the storage refuses.
    let ops: Vec<WriteOp> = script.flatten().collect();
    let never_stored = listed_entry(&transaction(4, 0));
    let refused_op = WriteOp::MarkProven {
        entry: never_stored,
        after: BlockHash::default(),
    };
    let refused_ops = [ops.clone(), vec![refused_op]].concat();
    let durations = on_disk.connect_write_durations();
    let num_writes_counted = durations.snapshot().count();
    catch_unwind(AssertUnwindSafe(|| on_disk.write(refused_ops))).unwrap_err();
    assert_eq!(contents(&on_disk), contents_before);
    // The refused write would have connected a block.
    assert_eq!(durations.snapshot().count(), num_writes_counted);
    drop(on_disk);
    let mut on_disk = open::<D>(&directory);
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

/// No block is above the last height, so none was disconnected to leave a head there.
fn a_disconnection_from_above_the_last_height_is_refused_and_changes_nothing<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open::<D>(&directory);
    let head_at = |height| ChainHead {
        hash: BlockHash::default(),
        height: Height(height),
        total_work: Work::from(1),
    };
    on_disk.write(vec![WriteOp::ConnectHead {
        head: head_at(u64::MAX),
    }]);
    let rows_before = every_row(&on_disk);
    let refused_op = WriteOp::DisconnectHead {
        new_head: head_at(u64::MAX),
    };
    catch_unwind(AssertUnwindSafe(|| on_disk.write(vec![refused_op]))).unwrap_err();
    assert_eq!(every_row(&on_disk), rows_before);

    on_disk.write(vec![WriteOp::DisconnectHead {
        new_head: head_at(u64::MAX - 1),
    }]);
    assert_eq!(on_disk.head(), Some(head_at(u64::MAX - 1)));
    assert_eq!(on_disk.table_rows(MAIN_CHAIN), []);
}

/// A panic would end only the task that reads, and the node would run on. For each damaged key the
/// test runs itself again in a process of its own, which reads that key.
#[test]
fn a_key_of_the_wrong_length_aborts_the_process() {
    const DATABASE_PATH: &str = "SPQ_TEST_DATABASE_PATH";
    let payment = transaction(1, 0);
    let entry = listed_entry(&payment);
    if let Some(path) = env::var_os(DATABASE_PATH) {
        let storage = DiskStorage::<RocksDatabase>::open(&path).unwrap();
        storage.checkpoint_heights();
        storage.tx(entry.tx_hash);
        return;
    }
    let entry_key = entry.storage_key();
    let long_entry_key = [entry_key.as_slice(), &[0]].concat();
    for (table, damaged_key) in [
        (CHECKPOINTS, b"short".as_slice()),
        (TXS, &entry_key[..entry_key.len() - 1]),
        (TXS, &long_entry_key),
    ] {
        let directory = TempDir::new().unwrap();
        let mut storage = open::<RocksDatabase>(&directory);
        let mut changes = Changes::default();
        // The rows are whole, so only the key's length can end the reader.
        changes.insert(TX_BODIES, entry.tx_hash.as_bytes(), payment.body.encode());
        changes.insert(table, damaged_key, payment.authorization.encode());
        storage.database.commit(changes, true).unwrap();
        drop(storage);
        assert_reader_aborts(&directory, DATABASE_PATH);
    }
}

/// Runs `a_key_of_the_wrong_length_aborts_the_process` in a process of its own, which reads the
/// database of `directory`, whose path `path_variable` gives it.
fn assert_reader_aborts(directory: &TempDir, path_variable: &str) {
    let mut reader = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "disk_storage::disk_storage_test::a_key_of_the_wrong_length_aborts_the_process",
        ])
        .env(
            path_variable,
            directory.path().join(RocksDatabase::ENGINE.database_name()),
        )
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while reader.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            reader.kill().unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    // One killed at the deadline ends with another signal.
    let sigabrt = 6;
    assert_eq!(reader.wait().unwrap().signal(), Some(sigabrt));
}

#[test]
fn the_successor_of_a_hash_is_above_every_key_that_starts_with_it_and_no_other() {
    let ends_with = |last_bytes: &[u8]| {
        let mut hash = [7; 32];
        hash[32 - last_bytes.len()..].copy_from_slice(last_bytes);
        hash
    };
    assert_eq!(successor(&ends_with(&[1])), Some(ends_with(&[2]).to_vec()));
    assert_eq!(
        successor(&ends_with(&[1, 0xff, 0xff])),
        Some([[7; 29].as_slice(), &[2]].concat())
    );
    assert_eq!(successor(&[0xff; 32]), None);
}

/// The hashes at the ends of the range of another, the last hash there is, whose range has no end,
/// and a key too short for a hash, which only a damaged table holds.
fn the_rows_of_a_hash_are_those_of_no_neighbor<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<D>(&directory);
    let mut before = [7; 32];
    before[31] = 0xfe;
    let mut hash = [7; 32];
    hash[31] = 0xff;
    let mut after = [7; 32];
    after[30..].copy_from_slice(&[8, 0]);
    let hashes = [before, hash, after, [0xff; 32]].map(TxHash::from);
    let block_hashes = [[0; 32], [0xff; 32]].map(BlockHash::from);
    let entry = |index: usize| TransferStatusEntry::Requested {
        release_time: u64::try_from(index).unwrap(),
    };
    let ops = hashes.iter().enumerate().flat_map(|(index, &tx_hash)| {
        block_hashes.map(|block_hash| WriteOp::PutTransferStatus {
            tx_hash,
            block_hash,
            entry: entry(index),
        })
    });
    storage.write(ops.collect());
    let mut short_key = Changes::default();
    short_key.insert(TRANSFER_STATUS, &after[..31], Vec::new());
    storage.database.commit(short_key, true).unwrap();
    for (index, tx_hash) in hashes.into_iter().enumerate() {
        assert_eq!(
            storage.transfer_status(tx_hash),
            block_hashes.map(|block_hash| (block_hash, entry(index)))
        );
    }
}

/// The bytes themselves: every engine gets its keys from one place, so no comparison of two engines
/// tells a wrong order.
fn numbers_in_keys_are_big_endian_so_heights_are_read_in_order<D: Database>() {
    let directory = TempDir::new().unwrap();
    let mut storage = open::<D>(&directory);
    // In little-endian the key of the first height is the larger one.
    let heights = [1, 256];
    let height_keys = [[0, 0, 0, 0, 0, 0, 0, 1], [0, 0, 0, 0, 0, 0, 1, 0]];
    let blocks = heights.map(|height| block(BlockHash::default(), height, 0));
    for (block_hash, stored) in &blocks {
        storage.write(vec![
            WriteOp::PutCheckpoint {
                chain_proof: chain_proof(*block_hash, stored.height.0, 1),
            },
            WriteOp::ConnectHead {
                head: head_of(*block_hash, stored),
            },
        ]);
    }
    assert_eq!(storage.checkpoint_heights(), heights.map(Height));
    assert_eq!(
        storage.main_chain().collect::<Vec<_>>(),
        blocks.map(|(block_hash, stored)| (stored.height, block_hash))
    );
    for table in [CHECKPOINTS, MAIN_CHAIN] {
        assert_eq!(
            storage.database.keys(table, <[u8]>::to_vec).unwrap(),
            height_keys.map(Vec::from),
            "{table}"
        );
    }

    let [first, second] = [transaction(1, 0), transaction(2, 0)];
    let second_hash = second.tx_hash(ChainId::DEVNET);
    let [(block_hash, stored), _] = blocks;
    storage.write(vec![store_block(
        stored,
        vec![signed_tx(first), signed_tx(second)],
    )]);
    let second_key = [
        second_hash.as_bytes().as_slice(),
        block_hash.as_bytes(),
        &[0, 0, 0, 1],
    ]
    .concat();
    let keys = storage.database.keys(TX_BLOCKS, <[u8]>::to_vec).unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.contains(&second_key));
}
