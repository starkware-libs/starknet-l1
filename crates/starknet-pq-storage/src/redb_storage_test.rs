use starknet_pq_pow::compact_target::CompactTarget;

use proptest::prelude::*;
use redb::TableHandle;
use starknet_pq_authorization_proof::{ProofBytes, ProofOutput};
use starknet_pq_ledger_core::transaction::{Transfer, Transfers};
use starknet_pq_ledger_core::{
    AccountPolicy, Action, Amount, Authorization, BLOCK_GAS_LIMIT, Delay, DelayParams, Digest,
    FeeParams, GasAmount, GasPrice, NetworkId, Nonce, PublicKey, RoleLists, SchemeSet, Signature,
    SignatureScheme, TransactionVersion, TripletIndex,
};
use starknet_pq_p2p::authorization_record::{AuthorizationRecord, KeyBits, SignerKeys};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::chain::{ChainIndex, ChainRecoveryError};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::executor::{Executor, SignedBody, StateFailure};
use starknet_pq_p2p::proven_range::ProvenRange;
use starknet_pq_p2p::release_outcome::{ReleaseEffect, ReleaseListEntry};
use starknet_pq_p2p::rules::FixedTargetRules;
use starknet_pq_p2p::storage::{BlockStatus, MemoryStorage};
use starknet_pq_p2p::transfer_status::{TransferEffect, TransferStatusEntry};
use starknet_pq_p2p::tx_execution::{ExecutionParams, Signers};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_pow::aux_pow::ChainId;
use starknet_pq_pow::bitcoin_job::BitcoinJob;
use starknet_pq_pow::work::Work;
use tempfile::TempDir;

use super::*;
use crate::generated_state_rows::{
    GENERATED_KEY_PARTS, account_policy_state, configured, generated_account_policy_state,
    generated_queue_key, generated_queued_transfer, generated_watcher, queue_key, queued_transfer,
};

/// A key of the test scheme's length that no seed gives: `sender` in every byte.
fn public_key(sender: u8) -> PublicKey {
    let scheme = SignatureScheme::SlhBlake2s128s;
    PublicKey::new(scheme, &vec![sender; scheme.public_key_bytes()])
        .expect("the scheme's key length")
}

fn sender_address(sender: u8) -> Address {
    public_key(sender).address()
}

/// The keys that signed a transaction of account `sender`, as a row without an authorization
/// holds them: the account's one key.
fn signers(sender: u8) -> RecordSigners {
    RecordSigners {
        owner: vec![public_key(sender).key_hash()],
        custodian: vec![],
    }
}

/// A payment of account `sender` at `nonce`.
/// Storage writes a transaction and reads it back and never verifies one, so its key and
/// signature are bytes of the scheme's lengths that no key signed: `sender` repeated for the
/// key, and the nonce's low byte for the signature.
fn transaction(sender: u8, nonce: u64) -> Transaction {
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
fn block(parent_hash: BlockHash, height: u64, salt: u8) -> (BlockHash, StoredHeader) {
    let header = BlockHeader {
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
    }
}

/// Writes that between them use every op: a chain of two blocks with transactions and their
/// undo records, a side block marked invalid, a reorg of one block, accounts and
/// bans, then rows that hold a transaction's body alone.
fn writes() -> Vec<Vec<WriteOp>> {
    let (tx_a, tx_b, tx_c) = (transaction(1, 0), transaction(2, 0), transaction(3, 0));
    let (hash_a, hash_b, hash_c) = (
        tx_a.tx_hash(NetworkId(1)),
        tx_b.tx_hash(NetworkId(1)),
        tx_c.tx_hash(NetworkId(1)),
    );
    let (entry_a, entry_b, entry_c) = (
        TxListEntry::of_transaction(&tx_a, NetworkId(1)),
        TxListEntry::of_transaction(&tx_b, NetworkId(1)),
        TxListEntry::of_transaction(&tx_c, NetworkId(1)),
    );
    let (genesis_hash, genesis) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let (side_hash, side) = block(genesis_hash, 1, 1);
    let (second_hash, second) = block(first_hash, 2, 0);
    let (address_a, address_b) = (sender_address(1), sender_address(2));
    vec![
        vec![
            WriteOp::PutBlock {
                block_hash: genesis_hash,
                stored: genesis,
                aux_pow: None,
                tx_list: vec![],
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
            tx_hash: tx_a.tx_hash(NetworkId(1)),
            transaction: tx_a,
        }],
        vec![
            WriteOp::PutTx {
                tx_hash: tx_b.tx_hash(NetworkId(1)),
                transaction: tx_b,
            },
            WriteOp::PutTx {
                tx_hash: tx_c.tx_hash(NetworkId(1)),
                transaction: tx_c,
            },
            WriteOp::PutBan {
                ip: "10.0.0.1".parse().unwrap(),
                banned_at: 13,
            },
            WriteOp::PutBan {
                ip: "2001:db8::1".parse().unwrap(),
                banned_at: 14,
            },
            WriteOp::PutBan {
                ip: "10.0.0.2".parse().unwrap(),
                banned_at: 15,
            },
        ],
        vec![
            // A ban that ended is deleted, and deleting one that is not there changes nothing.
            WriteOp::DeleteBan {
                ip: "10.0.0.2".parse().unwrap(),
            },
            WriteOp::DeleteBan {
                ip: "10.0.0.3".parse().unwrap(),
            },
            WriteOp::PutBlock {
                block_hash: first_hash,
                stored: first,
                aux_pow: Some(Box::new(aux_pow_of(&first))),
                tx_list: vec![entry_a, entry_b.clone()],
            },
            WriteOp::PutBlock {
                block_hash: side_hash,
                stored: side,
                aux_pow: Some(Box::new(aux_pow_of(&side))),
                tx_list: vec![entry_b, entry_c],
            },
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
            WriteOp::PutBlock {
                block_hash: second_hash,
                stored: second,
                aux_pow: Some(Box::new(aux_pow_of(&second))),
                tx_list: vec![],
            },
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
            WriteOp::PutProvenBody {
                tx_hash: hash_a,
                body: transaction(1, 0).body,
                signers: signers(1),
                after: genesis_hash,
            },
            WriteOp::PutProvenBody {
                tx_hash: hash_b,
                body: transaction(2, 0).body,
                signers: signers(2),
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
    proven_signers: Option<RecordSigners>,
}

/// What the tables hold of one stored block.
#[derive(Debug, PartialEq, Eq)]
struct BlockRows {
    block_hash: BlockHash,
    header: StoredHeader,
    aux_pow: Option<AuxPow>,
    tx_list: Option<Vec<TxListEntry>>,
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
    /// The known transactions as a block executes them, read in one go.
    signed_bodies_read_together: Vec<Option<(TxBody, RecordSigners)>>,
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
    bans: Vec<(IpAddr, u64)>,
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

fn assert_same_contents(on_disk: &RedbStorage, in_memory: &MemoryStorage) {
    let expected = contents(in_memory);
    assert_eq!(contents(on_disk), expected);

    // Every held transaction has exactly one row across the two tables.
    let mut expected_hashes: Vec<_> = expected
        .txs
        .iter()
        .filter(|tx| tx.held)
        .map(|tx| tx.tx_hash)
        .collect();
    let read = on_disk.database.begin_read().unwrap();
    let mut hashes = Vec::new();
    for table in [TXS, TX_BODIES] {
        for row in read.open_table(table).unwrap().iter().unwrap() {
            hashes.push(TxHash::from(*row.unwrap().0.value()));
        }
    }
    hashes.sort_unstable();
    expected_hashes.sort_unstable();
    assert_eq!(hashes, expected_hashes);
}

fn contents(storage: &impl Storage) -> Contents {
    let known_txs = [transaction(1, 0), transaction(2, 0), transaction(3, 0)];
    let known_tx_hashes: Vec<TxHash> = known_txs
        .iter()
        .map(|tx| tx.tx_hash(NetworkId(1)))
        .collect();
    let bodies_read_together = storage.tx_bodies(&known_tx_hashes);
    let signed_bodies_read_together = storage.signed_bodies(&known_tx_hashes);
    // Asked by hash, so a transaction that is no longer stored is looked up too.
    let txs: Vec<TxContents> = known_txs
        .iter()
        .map(|transaction| {
            let tx_hash = transaction.tx_hash(NetworkId(1));
            let mut blocks = storage.blocks_including(tx_hash);
            blocks.sort();
            TxContents {
                tx_hash,
                row: storage.tx(tx_hash),
                body: storage.tx_body(tx_hash),
                held: storage.has_tx(tx_hash),
                blocks_including: blocks,
                proven_by: storage.proven_by(tx_hash),
                proven_signers: storage.proven_signers(tx_hash),
            }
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
    let transfer_status = [transaction(1, 0), transaction(2, 0), transaction(3, 0)]
        .iter()
        .map(|tx| storage.transfer_status(tx.tx_hash(NetworkId(1))))
        .collect();
    let mut bans = storage.bans();
    bans.sort();
    let one_by_one: Vec<Option<TxBody>> =
        txs.iter().map(|tx: &TxContents| tx.body.clone()).collect();
    assert_eq!(bodies_read_together, one_by_one);
    // Read together, each is its row's body with the keys of its signatures, or its body
    // with the keys its row without an authorization was written with.
    let signed_one_by_one: Vec<Option<(TxBody, RecordSigners)>> = txs
        .iter()
        .map(|tx: &TxContents| {
            let signers = match &tx.row {
                Some(transaction) => RecordSigners::of_transaction(transaction),
                None => tx.proven_signers.clone()?,
            };
            Some((tx.body.clone()?, signers))
        })
        .collect();
    assert_eq!(signed_bodies_read_together, signed_one_by_one);
    Contents {
        txs,
        bodies_read_together,
        signed_bodies_read_together,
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
        bans,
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
fn proven_chain_writes() -> Vec<Vec<WriteOp>> {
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

#[test]
fn the_proven_chain_reads_back_as_from_the_memory_storage_and_outlives_a_reopen() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    {
        let mut on_disk = open(&directory);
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
    let reopened = open(&directory);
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
            assert!(must_survive_a_crash(&op), "{op:?}");
        }
    }
}

fn open(directory: &TempDir) -> RedbStorage {
    RedbStorage::open(directory.path().join("chain.redb")).unwrap()
}

#[test]
fn a_new_file_is_empty() {
    let directory = TempDir::new().unwrap();
    assert_same_contents(&open(&directory), &MemoryStorage::new());
}

#[test]
fn test_block_bodies_read_effects_by_inclusion_and_keep_missing_slots() {
    let directory = TempDir::new().unwrap();
    let mut disk = open(&directory);
    let block = BlockHash::from([7; 32]);
    let paid = transaction(1, 0);
    let queued = transaction(2, 0);
    let hashes = [
        paid.tx_hash(NetworkId(1)),
        TxHash::from([0; 32]),
        queued.tx_hash(NetworkId(1)),
    ];
    disk.write(vec![
        WriteOp::PutTx {
            tx_hash: hashes[0],
            transaction: paid,
        },
        WriteOp::PutProvenBody {
            tx_hash: hashes[2],
            body: queued.body,
            signers: signers(2),
            after: block,
        },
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

#[test]
fn every_write_reads_back_as_from_the_memory_storage() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open(&directory);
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
    assert_eq!(end.bans.len(), 2);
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
    // The first transaction stays held as its body alone, the second was verified by its
    // signature, the third is deleted.
    let (genesis_hash, _) = block(BlockHash::default(), 0, 0);
    let proven: Vec<Option<BlockHash>> = end.txs.iter().map(|tx| tx.proven_by).collect();
    assert_eq!(proven, vec![Some(genesis_hash), None, None]);
}

#[test]
fn transactions_read_in_one_go_are_those_read_one_by_one_in_order() {
    let directory = TempDir::new().unwrap();
    let mut on_disk = open(&directory);
    let (held, other, never_written) = (transaction(1, 0), transaction(2, 0), transaction(3, 0));
    on_disk.write(vec![
        WriteOp::PutTx {
            tx_hash: held.tx_hash(NetworkId(1)),
            transaction: held.clone(),
        },
        WriteOp::PutTx {
            tx_hash: other.tx_hash(NetworkId(1)),
            transaction: other.clone(),
        },
    ]);
    let tx_hashes = [
        other.tx_hash(NetworkId(1)),
        never_written.tx_hash(NetworkId(1)),
        held.tx_hash(NetworkId(1)),
        other.tx_hash(NetworkId(1)),
    ];
    assert_eq!(
        on_disk.txs(&tx_hashes),
        vec![Some(other.clone()), None, Some(held), Some(other)]
    );
    assert_eq!(on_disk.txs(&[]), vec![]);
}

#[test]
fn recovery_rejects_a_missing_height_and_a_mismatched_head() {
    let directory = TempDir::new().unwrap();
    let mut storage = open(&directory);
    for ops in writes() {
        storage.write(ops);
        if storage.head().unwrap().height == Height(2) {
            break;
        }
    }
    let head = storage.head().unwrap();
    assert_eq!(head.height, Height(2));
    let transaction = storage.database.begin_write().unwrap();
    transaction
        .open_table(MAIN_CHAIN)
        .unwrap()
        .remove(1)
        .unwrap();
    transaction.commit().unwrap();
    drop(storage);

    let mut storage = open(&directory);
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

#[test]
fn a_reopened_file_holds_every_write() {
    let directory = TempDir::new().unwrap();
    let mut in_memory = MemoryStorage::new();
    for ops in writes() {
        let mut on_disk = open(&directory);
        on_disk.write(ops.clone());
        in_memory.write(ops);
        drop(on_disk);
        assert_same_contents(&open(&directory), &in_memory);
    }
}

#[test]
fn a_write_is_applied_in_order() {
    let directory = TempDir::new().unwrap();
    let mut storage = open(&directory);
    let ip = "10.0.0.1".parse().unwrap();
    storage.write(vec![
        WriteOp::PutBan { ip, banned_at: 1 },
        WriteOp::PutBan { ip, banned_at: 2 },
    ]);
    assert_eq!(storage.bans(), vec![(ip, 2)]);
}

#[test]
fn a_file_another_process_holds_open_is_refused() {
    let directory = TempDir::new().unwrap();
    let _held = open(&directory);
    let error = RedbStorage::open(directory.path().join("chain.redb")).unwrap_err();
    assert!(matches!(error, OpenError::Database(_)), "{error}");
}

#[test]
fn test_a_database_without_a_marker_is_refused_without_changing_its_rows() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("chain.redb");
    let whole = transaction(1, 0);
    let tx_hash = *whole.tx_hash(NetworkId(1)).as_bytes();
    {
        let database = Database::create(&path).unwrap();
        let write = database.begin_write().unwrap();
        {
            let mut chain_meta = write.open_table(CHAIN_META).unwrap();
            chain_meta
                .insert("unrelated", 15_u64.to_be_bytes().as_slice())
                .unwrap();
            write
                .open_table(TXS)
                .unwrap()
                .insert(&tx_hash, whole.encode().as_slice())
                .unwrap();
            write
                .open_table(PROVEN_TXS)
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
    let txs = read.open_table(TXS).unwrap();
    assert_eq!(
        txs.get(&tx_hash).unwrap().unwrap().value(),
        whole.encode().as_slice()
    );
    assert_eq!(
        read.open_table(PROVEN_TXS)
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
    let before = tables_and_meta_rows(&path);
    let error = RedbStorage::open(&path).unwrap_err();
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

#[test]
fn an_aux_pow_is_stored_with_its_block_and_outlives_a_reopen() {
    let directory = TempDir::new().unwrap();
    let (genesis_hash, genesis) = block(BlockHash::default(), 0, 0);
    let (first_hash, first) = block(genesis_hash, 1, 0);
    let mut storage = open(&directory);
    storage.write(vec![
        WriteOp::PutBlock {
            block_hash: genesis_hash,
            stored: genesis,
            aux_pow: None,
            tx_list: vec![],
        },
        WriteOp::PutBlock {
            block_hash: first_hash,
            stored: first,
            aux_pow: Some(Box::new(aux_pow_of(&first))),
            tx_list: vec![],
        },
    ]);
    // A status change rewrites the header row and leaves the AuxPoW alone.
    storage.write(vec![WriteOp::SetBlockStatus {
        block_hash: first_hash,
        status: BlockStatus::StateInvalid,
    }]);
    let check = |storage: &RedbStorage| {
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
    check(&open(&directory));
}

#[test]
fn a_file_stays_bound_to_the_network_params_it_was_first_given() {
    let directory = TempDir::new().unwrap();
    let mut storage = open(&directory);
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    assert_eq!(storage.bind_to_network(b"network 1"), Ok(()));
    let other = OtherNetwork {
        stored: b"network 1".to_vec(),
    };
    assert_eq!(storage.bind_to_network(b"network 2"), Err(other.clone()));
    drop(storage);
    // Across opens too, and a refused call did not replace what is stored.
    let mut reopened = open(&directory);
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
        3 => (any::<u128>(),any::<u64>()).prop_map(|(balance,nonce)|account(balance,nonce)),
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

/// The rows of a table keyed by 32 bytes, as key and value bytes, in the table's order.
type TableBytes = Vec<([u8; 32], Vec<u8>)>;

/// The rows of `table` as the file holds them, key and value bytes, in the table's order.
fn table_bytes(storage: &RedbStorage, table: TableDefinition<'_, HashKey, &[u8]>) -> TableBytes {
    let table = storage
        .database
        .begin_read()
        .unwrap()
        .open_table(table)
        .unwrap();
    table
        .iter()
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (*key.value(), value.value().to_vec())
        })
        .collect()
}

/// The rows of the `accounts` table as the file holds them.
fn accounts_table_bytes(storage: &RedbStorage) -> TableBytes {
    table_bytes(storage, ACCOUNTS)
}

/// The rows of the state tables, as key and value bytes, each table in its own order.
#[derive(Debug, Default, PartialEq, Eq)]
struct StateTablesBytes {
    /// Account records, policy states and watcher histories.
    keyed_by_32_bytes: [TableBytes; 3],
    delayed_transfers: Vec<([u8; DELAYED_TRANSFER_KEY_BYTES], Vec<u8>)>,
    /// The rows of `delayed_meta`: the next sequence number, or none.
    delayed_meta: Vec<(String, u64)>,
}

/// The rows of the state tables as the file holds them.
fn state_tables_bytes(storage: &RedbStorage) -> StateTablesBytes {
    let read = storage.database.begin_read().unwrap();
    StateTablesBytes {
        keyed_by_32_bytes: [
            table_bytes(storage, ACCOUNTS),
            table_bytes(storage, ACCOUNT_POLICY_STATES),
            table_bytes(storage, WATCHER_HISTORY),
        ],
        delayed_transfers: read
            .open_table(DELAYED_TRANSFERS)
            .unwrap()
            .iter()
            .unwrap()
            .map(|row| {
                let (key, value) = row.unwrap();
                (*key.value(), value.value().to_vec())
            })
            .collect(),
        delayed_meta: read
            .open_table(DELAYED_META)
            .unwrap()
            .iter()
            .unwrap()
            .map(|row| {
                let (key, value) = row.unwrap();
                (key.value().to_owned(), value.value())
            })
            .collect(),
    }
}

/// The rows of the state tables that hold `in_memory`'s state: one per row, none for an
/// absent one, each table in key order, which is the table's.
fn expected_state_tables_bytes(in_memory: &MemoryStorage) -> StateTablesBytes {
    let mut tables = StateTablesBytes::default();
    for row in in_memory.state_rows() {
        match row {
            StateRow::Account(address, record) => {
                tables.keyed_by_32_bytes[0].push((*address.as_bytes(), encode_account(&record)));
            }
            StateRow::AccountPolicyState(address, policy) => {
                let policy = policy.expect("a row that is there is not absent");
                tables.keyed_by_32_bytes[1].push((*address.as_bytes(), policy.encode()));
            }
            StateRow::Watcher(address, watcher) => {
                tables.keyed_by_32_bytes[2].push((*address.as_bytes(), watcher.encode()));
            }
            StateRow::DelayedTransfer(key, delayed_transfer) => {
                let delayed_transfer = delayed_transfer.expect("a row that is there is not absent");
                tables
                    .delayed_transfers
                    .push((key.to_bytes(), delayed_transfer.encode()));
            }
            StateRow::DelayedSequence(next_sequence_number) => {
                tables
                    .delayed_meta
                    .push((NEXT_SEQUENCE_NUMBER_KEY.to_owned(), next_sequence_number));
            }
        }
    }
    tables
}

/// Checks that the two storages read the same state and the same undo records, and that the
/// file's state tables are the memory storage's state, row for row and byte for byte.
fn assert_same_state_and_undo_records(
    on_disk: &RedbStorage,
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
    assert_eq!(
        state_tables_bytes(on_disk),
        expected_state_tables_bytes(in_memory)
    );
}

/// A generated block: the index of the account it rewards, and its transactions, each one
/// transfer as (sender, recipient, amount) with the accounts by index.
type GeneratedBlock = (u8, Vec<(u8, u8, u128)>);

/// The transactions of `block` against the state `on_disk` holds, each body with the key hash
/// of its sender, which signs it: each nonce is the sender's at that point of the block.
fn generated_txs(
    executor: &Executor,
    on_disk: &RedbStorage,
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

proptest::proptest! {
    // Every write of the state is synced to the disk, so the cases are few.
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

    /// Differential: after any writes of state rows and undo records, the file reads as the
    /// memory storage does, its state tables hold that state byte for byte, with no
    /// row for an absent value, and it reads the same once reopened.
    #[test]
    fn any_writes_of_state_rows_and_undo_records_read_back_as_from_the_memory_storage(
        writes in proptest::collection::vec(
            proptest::collection::vec(generated_state_op(), 1..6),
            1..6,
        ),
    ) {
        let directory = TempDir::new().unwrap();
        let mut on_disk = open(&directory);
        let mut in_memory = MemoryStorage::new();
        let block_hashes: Vec<BlockHash> =
            (0..NUM_GENERATED_BLOCKS).map(generated_block_hash).collect();
        for ops in writes {
            on_disk.write(ops.clone());
            in_memory.write(ops);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
        drop(on_disk);
        assert_same_state_and_undo_records(&open(&directory), &in_memory, &block_hashes);
    }

    /// Undo, on disk: generated blocks are applied to the state the file holds and reverted
    /// newest first from the undo records it holds. After each revert the `accounts` table is
    /// byte for byte what it was before the block, and at every step the file reads as the
    /// memory storage given the same writes.
    #[test]
    fn blocks_applied_then_reverted_leave_the_accounts_table_byte_for_byte_as_it_was(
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
    ) {
        let rules = FixedTargetRules {
            chain_id: ChainId(1),
            target: CompactTarget::EASIEST,
            reward: Amount(1_000),
        };
        let params=ExecutionParams{network:NetworkId(1),signature_schemes:SchemeSet::single(SignatureScheme::SlhBlake2s128s),
        fee_params: FeeParams::new(GasPrice(1),GasPrice(1_000)).unwrap(),
        delay_params:DelayParams::new(BLOCK_GAS_LIMIT)
            .unwrap(),
        };
        let directory = TempDir::new().unwrap();
        let mut on_disk = open(&directory);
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
        let mut applied: Vec<(BlockHeader, TableBytes)> = Vec::new();
        let mut block_hashes: Vec<BlockHash> = Vec::new();
        let mut parent_hash = BlockHash::default();
        for block in &blocks {
            let bytes_at_head = accounts_table_bytes(&on_disk);
            let txs = generated_txs(&executor, &on_disk, block);
            let signed: Vec<SignedBody<'_>> = txs
                .iter()
                .map(|(body, owner)| SignedBody {
                    body,
                    signers:owner,
                })
                .collect();
            let mut header = BlockHeader {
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
            proptest::prop_assert_eq!(accounts_table_bytes(&on_disk), bytes_before_block);
            proptest::prop_assert_eq!(on_disk.block_undo(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_signer_keys(header.hash()), None);
            proptest::prop_assert_eq!(on_disk.block_releases(header.hash()), None);
            assert_same_state_and_undo_records(&on_disk, &in_memory, &block_hashes);
        }
    }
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

#[test]
fn test_watcher_undo_restores_a_full_history_after_pruning_and_reopen() {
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
    assert_eq!(next.history(), full.history());
    // Keep the seven raises exactly at the cutoff and prune all earlier ones.
    next.transition(Delay::TwoHours, 2 * window).unwrap();
    assert_eq!(next.history().increases().len(), 8);

    let directory = TempDir::new().unwrap();
    let (block_hash, stored) = block(BlockHash::default(), 1, 7);
    let mut disk = open(&directory);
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
        assert_eq!(
            state_tables_bytes(&disk),
            expected_state_tables_bytes(&memory)
        );
    }
    drop(disk);
    let mut disk = open(&directory);
    assert_eq!(disk.watcher(address), next);
    let undo = disk.block_undo(block_hash).unwrap();
    disk.write(Executor::new(0).revert(&stored.header, undo, &[]));
    assert_eq!(disk.watcher(address), full);
    assert_eq!(disk.block_undo(block_hash), None);
    disk.write(vec![WriteOp::PutStateRow(StateRow::Watcher(
        address,
        WatcherState::default(),
    ))]);
    assert!(table_bytes(&disk, WATCHER_HISTORY).is_empty());
}
