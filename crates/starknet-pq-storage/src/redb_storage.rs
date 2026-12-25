//! [`Storage`] in a redb database file.
//!
//! One [`Storage::write`] call is one redb write transaction, so it is applied whole or not at
//! all, also across a crash. A write that changes the chain or the execution state is synced to
//! disk before the call returns. Peer scores can wait until the next synced write, and so can a
//! write of the pruning pass alone: its floors are in it, so a pass that a crash loses runs again.
//! Unconfirmed pool transactions never need a disk write.
//!
//! The trait's reads and writes are infallible. A failure of the file or a row that does not
//! decode leaves nothing to continue on, so the process is aborted.

use core::fmt;
use std::net::IpAddr;
use std::path::Path;

use redb::{
    AccessGuard, Database, Durability, MultimapTableDefinition, ReadOnlyTable, ReadTransaction,
    ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction,
};
use starknet_pq_ledger_core::encoding::{Decode, DecodeError, Encode, Reader, decode_exact};
use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{
    AccountPolicyState, AccountRecord, DELAYED_TRANSFER_KEY_BYTES, DIGEST_BYTES, DelayedTransfer,
    DelayedTransferKey, TxBody, WatcherState,
};
use starknet_pq_p2p::authorization_record::{AuthorizationRecord, SignerKeys};
use starknet_pq_p2p::chain_proof::ChainProof;
use starknet_pq_p2p::hash::{Address, BlockHash, TxHash};
use starknet_pq_p2p::proven_range::ProvenRange;
use starknet_pq_p2p::release_outcome::ReleaseListEntry;
use starknet_pq_p2p::storage::{
    BlockBody, BlockUndo, ChainHead, PruneFloors, PruneLeftover, StateRow, StateStorage, Storage,
    StoredAuthorization, StoredHeader, WriteOp,
};
use starknet_pq_p2p::transfer_status::TransferStatusEntry;
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::units::Height;
use starknet_pq_pow::aux_pow::AuxPow;

use crate::connect_write_durations::ConnectWriteDurations;
use crate::disk_storage::{
    DiskStorage, FORMAT_VERSION, OtherNetwork, TRANSFER_STATUS_KEY_BYTES, decoded, format_marker,
    or_abort, proven_mark, signatures, transfer_status_key,
};
use crate::storage_engine::StorageEngine;
use crate::table_names::{
    self, FORMAT_VERSION_KEY, HEAD_KEY, LATEST_CHAIN_PROOF_KEY, NETWORK_PARAMS_KEY,
    NEXT_SEQUENCE_NUMBER_KEY, PRUNE_FLOORS_KEY, PRUNE_LEFTOVER_KEY,
};
use crate::table_rows::{
    decode_account, decode_block_records, decode_block_releases, decode_block_signer_keys,
    decode_block_undo, decode_chain_head, decode_prune_floors, decode_prune_leftover,
    decode_stored_header, decode_tx_list, encode_account, encode_authorization,
    encode_block_records, encode_block_releases, encode_block_signer_keys, encode_block_undo,
    encode_chain_head, encode_prune_floors, encode_prune_leftover, encode_stored_header,
    encode_tx_list, score_key,
};

type HashKey = &'static [u8; 32];
type EntryKey = &'static [u8; 2 * DIGEST_BYTES];
type BodyTable = ReadOnlyTable<HashKey, &'static [u8]>;
type EntryTable = ReadOnlyTable<EntryKey, &'static [u8]>;

const TX_BODIES: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table_names::TX_BODIES);
const TXS: TableDefinition<'_, EntryKey, &[u8]> = TableDefinition::new(table_names::TXS);
const HEADERS: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table_names::HEADERS);
const AUX_POWS: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table_names::AUX_POWS);
const BLOCK_TXS: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table_names::BLOCK_TXS);
const TX_BLOCKS: MultimapTableDefinition<'_, HashKey, (HashKey, u32)> =
    MultimapTableDefinition::new(table_names::TX_BLOCKS);
const MAIN_CHAIN: TableDefinition<'_, u64, HashKey> = TableDefinition::new(table_names::MAIN_CHAIN);
const ACCOUNTS: TableDefinition<'_, HashKey, &[u8]> = TableDefinition::new(table_names::ACCOUNTS);
const ACCOUNT_POLICY_STATES: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::ACCOUNT_POLICY_STATES);
const WATCHER_HISTORY: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::WATCHER_HISTORY);
const DELAYED_TRANSFERS: TableDefinition<'_, &[u8; DELAYED_TRANSFER_KEY_BYTES], &[u8]> =
    TableDefinition::new(table_names::DELAYED_TRANSFERS);
const DELAYED_META: TableDefinition<'_, &str, u64> =
    TableDefinition::new(table_names::DELAYED_META);
const BLOCK_UNDO: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::BLOCK_UNDO);
const PEER_SCORES: TableDefinition<'_, &str, u8> = TableDefinition::new(table_names::PEER_SCORES);
const CHAIN_META: TableDefinition<'_, &str, &[u8]> = TableDefinition::new(table_names::CHAIN_META);
const PROVEN_RANGES: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::PROVEN_RANGES);
const BLOCK_RECORDS: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::BLOCK_RECORDS);
const BLOCK_SIGNER_KEYS: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::BLOCK_SIGNER_KEYS);
const BLOCK_RELEASES: TableDefinition<'_, HashKey, &[u8]> =
    TableDefinition::new(table_names::BLOCK_RELEASES);
const TRANSFER_STATUS: TableDefinition<'_, &[u8; TRANSFER_STATUS_KEY_BYTES], &[u8]> =
    TableDefinition::new(table_names::TRANSFER_STATUS);
const CHECKPOINTS: TableDefinition<'_, u64, &[u8]> = TableDefinition::new(table_names::CHECKPOINTS);

/// The most bytes redb caches of the file in memory: 256 MiB. Its own default is 1 GiB, which a
/// node under load fills and then keeps.
const CACHE_MAX_BYTES: usize = 1 << 28;

/// Why a database file could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The file could not be created or opened: an I/O error, a file that is not a redb
    /// database, or one that another process holds open.
    Database(redb::DatabaseError),
    /// The tables could not be created or read.
    Tables(redb::Error),
    /// The file marker is invalid or absent (empty `found`).
    FormatVersion { found: Vec<u8> },
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "{error}"),
            Self::Tables(error @ redb::Error::TableTypeMismatch { .. }) => write!(
                formatter,
                "{error}, this build requires a fresh data directory for the current storage layout"
            ),
            Self::Tables(error) => write!(formatter, "{error}"),
            Self::FormatVersion { found } => write!(
                formatter,
                "the storage has an incompatible format marker {found:?}, this build reads version \
                 {FORMAT_VERSION}"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

/// Whose format a database file is in, as its `chain_meta` rows say.
enum StoredFormat {
    /// This build's: [`FORMAT_VERSION`], or a new file.
    ThisBuild,
    /// Another version, `found`.
    Other { found: Vec<u8> },
}

/// The tables in a redb database file.
#[derive(Debug)]
pub struct RedbStorage {
    database: Database,
    connect_write_durations: ConnectWriteDurations,
}

impl DiskStorage for RedbStorage {
    const ENGINE: StorageEngine = StorageEngine::Redb;

    type OpenError = OpenError;

    fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let database = Database::builder()
            .set_cache_size(CACHE_MAX_BYTES)
            .create(path)
            .map_err(OpenError::Database)?;
        match Self::create_tables(&database).map_err(OpenError::Tables)? {
            StoredFormat::ThisBuild => Ok(Self {
                database,
                connect_write_durations: ConnectWriteDurations::default(),
            }),
            StoredFormat::Other { found } => Err(OpenError::FormatVersion { found }),
        }
    }

    fn connect_write_durations(&self) -> ConnectWriteDurations {
        self.connect_write_durations.clone()
    }

    fn bind_to_network(&mut self, params: &[u8]) -> Result<(), OtherNetwork> {
        match or_abort("chain_meta", self.try_bind_to_network(params)) {
            Some(stored) if stored != params => Err(OtherNetwork { stored }),
            _ => Ok(()),
        }
    }
}

impl RedbStorage {
    /// The parameters the file was bound to before this call, storing `params` if none.
    fn try_bind_to_network(&self, params: &[u8]) -> Result<Option<Vec<u8>>, redb::Error> {
        let transaction = begin_write(&self.database)?;
        let stored = {
            let mut chain_meta = transaction.open_table(CHAIN_META)?;
            let stored = chain_meta
                .get(NETWORK_PARAMS_KEY)?
                .map(|row| row.value().to_vec());
            if stored.is_none() {
                chain_meta.insert(NETWORK_PARAMS_KEY, params)?;
            }
            stored
        };
        transaction.commit()?;
        Ok(stored)
    }

    /// Creates the tables a new file lacks, so that reads never meet a missing table, and
    /// says whose format the file is in; a new file gets this build's. A file of another
    /// format is left as it is: nothing is created, migrated or deleted in a file this build
    /// refuses.
    fn create_tables(database: &Database) -> Result<StoredFormat, redb::Error> {
        let transaction = begin_write(database)?;
        let is_new = transaction.list_tables()?.next().is_none()
            && transaction.list_multimap_tables()?.next().is_none();
        let marker = format_marker(FORMAT_VERSION);
        {
            let mut meta = transaction.open_table(CHAIN_META)?;
            if is_new {
                meta.insert(FORMAT_VERSION_KEY, marker.as_slice())?;
            } else {
                // Only an empty database may acquire a marker. On refusal the transaction
                // rolls back, including any table created by open_table.
                let stored = meta.get(FORMAT_VERSION_KEY)?;
                let found = stored.as_ref().map_or(&[][..], |row| row.value());
                if found != marker {
                    return Ok(StoredFormat::Other {
                        found: found.to_vec(),
                    });
                }
            }
        }
        {
            transaction.open_table(TXS)?;
            transaction.open_table(HEADERS)?;
            transaction.open_table(AUX_POWS)?;
            transaction.open_table(BLOCK_TXS)?;
            transaction.open_multimap_table(TX_BLOCKS)?;
            transaction.open_table(MAIN_CHAIN)?;
            transaction.open_table(ACCOUNTS)?;
            transaction.open_table(ACCOUNT_POLICY_STATES)?;
            transaction.open_table(WATCHER_HISTORY)?;
            transaction.open_table(DELAYED_TRANSFERS)?;
            transaction.open_table(DELAYED_META)?;
            transaction.open_table(BLOCK_UNDO)?;
            transaction.open_table(BLOCK_SIGNER_KEYS)?;
            transaction.open_table(BLOCK_RELEASES)?;
            transaction.open_table(TRANSFER_STATUS)?;
            transaction.open_table(PEER_SCORES)?;
            transaction.open_table(PROVEN_RANGES)?;
            transaction.open_table(BLOCK_RECORDS)?;
            transaction.open_table(CHECKPOINTS)?;
            transaction.open_table(TX_BODIES)?;
        }
        transaction.commit()?;
        Ok(StoredFormat::ThisBuild)
    }

    fn try_write(&self, ops: Vec<WriteOp>) -> Result<(), redb::Error> {
        let mut transaction = begin_write(&self.database)?;
        let durability = if ops.iter().any(WriteOp::must_survive_a_crash) {
            Durability::Immediate
        } else {
            Durability::None
        };
        transaction.set_durability(durability)?;
        {
            let mut txs = transaction.open_table(TXS)?;
            let mut headers = transaction.open_table(HEADERS)?;
            let mut aux_pows = transaction.open_table(AUX_POWS)?;
            let mut block_txs = transaction.open_table(BLOCK_TXS)?;
            let mut tx_blocks = transaction.open_multimap_table(TX_BLOCKS)?;
            let mut main_chain = transaction.open_table(MAIN_CHAIN)?;
            let mut accounts = transaction.open_table(ACCOUNTS)?;
            let mut account_policy_states = transaction.open_table(ACCOUNT_POLICY_STATES)?;
            let mut watchers = transaction.open_table(WATCHER_HISTORY)?;
            let mut delayed_transfers = transaction.open_table(DELAYED_TRANSFERS)?;
            let mut delayed_meta = transaction.open_table(DELAYED_META)?;
            let mut block_undo = transaction.open_table(BLOCK_UNDO)?;
            let mut block_signer_keys = transaction.open_table(BLOCK_SIGNER_KEYS)?;
            let mut block_releases = transaction.open_table(BLOCK_RELEASES)?;
            let mut transfer_status = transaction.open_table(TRANSFER_STATUS)?;
            let mut peer_scores = transaction.open_table(PEER_SCORES)?;
            let mut chain_meta = transaction.open_table(CHAIN_META)?;
            let mut tx_bodies = transaction.open_table(TX_BODIES)?;
            let mut proven_ranges = transaction.open_table(PROVEN_RANGES)?;
            let mut block_records = transaction.open_table(BLOCK_RECORDS)?;
            let mut checkpoints = transaction.open_table(CHECKPOINTS)?;
            for op in ops {
                match op {
                    WriteOp::PutTx {
                        transaction,
                        tx_hash,
                    } => {
                        let (entry, body, authorization) =
                            StoredAuthorization::from_transaction(tx_hash, transaction);
                        let key = entry.storage_key();
                        if txs
                            .get(&key)?
                            .is_none_or(|row| proven_mark(row.value()).is_some())
                        {
                            if tx_bodies.get(tx_hash.as_bytes())?.is_none() {
                                tx_bodies.insert(tx_hash.as_bytes(), body.encode().as_slice())?;
                            }
                            txs.insert(&key, encode_authorization(&authorization).as_slice())?;
                        }
                    }
                    WriteOp::MarkProven { entry, after } => {
                        let key = entry.storage_key();
                        let mark = txs
                            .get(&key)?
                            .map(|row| proven_mark(row.value()))
                            .expect("a covered entry is stored with its block");
                        if mark.is_none() {
                            let mark = StoredAuthorization::Proven(after);
                            txs.insert(&key, encode_authorization(&mark).as_slice())?;
                        }
                    }
                    WriteOp::PutBlock {
                        block_hash,
                        stored,
                        aux_pow,
                        transactions,
                    } => {
                        let mut tx_list = Vec::with_capacity(transactions.len());
                        for (index, transaction) in transactions.into_iter().enumerate() {
                            let (entry, copy) = transaction.into_parts();
                            let key = entry.storage_key();
                            let hash = entry.tx_hash.as_bytes();
                            if let Some((body, authorization)) = copy {
                                if tx_bodies.get(hash)?.is_none() {
                                    tx_bodies.insert(hash, body.encode().as_slice())?;
                                }
                                if txs.get(&key)?.is_none() {
                                    txs.insert(
                                        &key,
                                        encode_authorization(&authorization).as_slice(),
                                    )?;
                                }
                            } else {
                                assert!(
                                    tx_bodies.get(hash)?.is_some() && txs.get(&key)?.is_some(),
                                    "a block must supply each body and entry it does not reuse"
                                );
                            }
                            let position =
                                u32::try_from(index).expect("the block transaction count fits u32");
                            tx_blocks.insert(hash, (block_hash.as_bytes(), position))?;
                            tx_list.push(entry);
                        }
                        if let Some(aux_pow) = aux_pow {
                            aux_pows.insert(block_hash.as_bytes(), aux_pow.encode().as_slice())?;
                        }
                        headers.insert(
                            block_hash.as_bytes(),
                            encode_stored_header(&stored).as_slice(),
                        )?;
                        block_txs
                            .insert(block_hash.as_bytes(), encode_tx_list(&tx_list).as_slice())?;
                    }
                    WriteOp::SetBlockStatus { block_hash, status } => {
                        let stored = headers
                            .get(block_hash.as_bytes())?
                            .map(|row| decoded("headers", row.value(), decode_stored_header));
                        if let Some(stored) = stored {
                            let stored = StoredHeader { status, ..stored };
                            headers.insert(
                                block_hash.as_bytes(),
                                encode_stored_header(&stored).as_slice(),
                            )?;
                        }
                    }
                    WriteOp::ConnectHead { head } => {
                        main_chain.insert(head.height.0, head.hash.as_bytes())?;
                        chain_meta.insert(HEAD_KEY, encode_chain_head(&head).as_slice())?;
                    }
                    WriteOp::DisconnectHead { new_head } => {
                        main_chain.remove(new_head.height.0 + 1)?;
                        chain_meta.insert(HEAD_KEY, encode_chain_head(&new_head).as_slice())?;
                    }
                    WriteOp::PutStateRow(row) => {
                        let absent = row.is_absent();
                        match row {
                            StateRow::Account(address, _) if absent => {
                                accounts.remove(address.as_bytes())?;
                            }
                            StateRow::Account(address, record) => {
                                accounts.insert(
                                    address.as_bytes(),
                                    encode_account(&record).as_slice(),
                                )?;
                            }
                            StateRow::AccountPolicyState(address, None) => {
                                account_policy_states.remove(address.as_bytes())?;
                            }
                            StateRow::AccountPolicyState(address, Some(policy_state)) => {
                                account_policy_states
                                    .insert(address.as_bytes(), policy_state.encode().as_slice())?;
                            }
                            StateRow::Watcher(address, _) if absent => {
                                watchers.remove(address.as_bytes())?;
                            }
                            StateRow::Watcher(address, watcher) => {
                                watchers.insert(address.as_bytes(), watcher.encode().as_slice())?;
                            }
                            StateRow::DelayedTransfer(key, None) => {
                                delayed_transfers.remove(&key.to_bytes())?;
                            }
                            StateRow::DelayedTransfer(key, Some(delayed_transfer)) => {
                                delayed_transfers.insert(
                                    &key.to_bytes(),
                                    delayed_transfer.encode().as_slice(),
                                )?;
                            }
                            StateRow::DelayedSequence(_) if absent => {
                                delayed_meta.remove(NEXT_SEQUENCE_NUMBER_KEY)?;
                            }
                            StateRow::DelayedSequence(next_sequence_number) => {
                                delayed_meta
                                    .insert(NEXT_SEQUENCE_NUMBER_KEY, next_sequence_number)?;
                            }
                        }
                    }
                    WriteOp::PutBlockUndo { block_hash, undo } => {
                        block_undo
                            .insert(block_hash.as_bytes(), encode_block_undo(&undo).as_slice())?;
                    }
                    WriteOp::DeleteBlockUndo { block_hash } => {
                        block_undo.remove(block_hash.as_bytes())?;
                    }
                    WriteOp::PutBlockSignerKeys {
                        block_hash,
                        signer_keys,
                    } => {
                        block_signer_keys.insert(
                            block_hash.as_bytes(),
                            encode_block_signer_keys(&signer_keys).as_slice(),
                        )?;
                    }
                    WriteOp::DeleteBlockSignerKeys { block_hash } => {
                        block_signer_keys.remove(block_hash.as_bytes())?;
                    }
                    WriteOp::PutBlockReleases {
                        block_hash,
                        releases,
                    } => {
                        block_releases.insert(
                            block_hash.as_bytes(),
                            encode_block_releases(&releases).as_slice(),
                        )?;
                    }
                    WriteOp::DeleteBlockReleases { block_hash } => {
                        block_releases.remove(block_hash.as_bytes())?;
                    }
                    WriteOp::PutTransferStatus {
                        tx_hash,
                        block_hash,
                        entry,
                    } => {
                        transfer_status.insert(
                            &transfer_status_key(tx_hash, block_hash),
                            entry.encode().as_slice(),
                        )?;
                    }
                    WriteOp::DeleteTransferStatus {
                        tx_hash,
                        block_hash,
                    } => {
                        transfer_status.remove(&transfer_status_key(tx_hash, block_hash))?;
                    }
                    WriteOp::PutScore { ip, score } => {
                        peer_scores.insert(score_key(ip).as_str(), score)?;
                    }
                    WriteOp::DeleteScore { ip } => {
                        peer_scores.remove(score_key(ip).as_str())?;
                    }
                    WriteOp::PutProvenRange { range } => {
                        proven_ranges.insert(range.after.as_bytes(), range.encode().as_slice())?;
                    }
                    WriteOp::DeleteProvenRange { after } => {
                        proven_ranges.remove(after.as_bytes())?;
                    }
                    WriteOp::PutBlockRecords {
                        block_hash,
                        records,
                    } => {
                        block_records.insert(
                            block_hash.as_bytes(),
                            encode_block_records(&records).as_slice(),
                        )?;
                    }
                    WriteOp::DeleteBlockRecords { block_hash } => {
                        block_records.remove(block_hash.as_bytes())?;
                    }
                    WriteOp::PutCheckpoint { chain_proof } => {
                        checkpoints
                            .insert(chain_proof.last_height.0, chain_proof.encode().as_slice())?;
                    }
                    WriteOp::DeleteCheckpoint { last_height } => {
                        checkpoints.remove(last_height.0)?;
                    }
                    WriteOp::PutChainProof { chain_proof } => {
                        chain_meta
                            .insert(LATEST_CHAIN_PROOF_KEY, chain_proof.encode().as_slice())?;
                    }
                    WriteOp::DeleteChainProof => {
                        chain_meta.remove(LATEST_CHAIN_PROOF_KEY)?;
                    }
                    WriteOp::PruneBlock {
                        block_hash,
                        undo,
                        list,
                    } => {
                        // A row that is not there is skipped: `remove` of one changes nothing.
                        if undo {
                            block_undo.remove(block_hash.as_bytes())?;
                        }
                        if list {
                            block_txs.remove(block_hash.as_bytes())?;
                        }
                    }
                    WriteOp::PruneTxs {
                        block_hash,
                        first_position,
                        listed,
                        entries,
                        bodies,
                    } => {
                        // A row that is not there is skipped, as above.
                        for (position, tx_hash) in (first_position..).zip(listed) {
                            tx_blocks
                                .remove(tx_hash.as_bytes(), (block_hash.as_bytes(), position))?;
                        }
                        for entry in entries {
                            txs.remove(&entry.storage_key())?;
                        }
                        for tx_hash in bodies {
                            tx_bodies.remove(tx_hash.as_bytes())?;
                        }
                    }
                    WriteOp::SetPruneFloors { floors } => {
                        chain_meta
                            .insert(PRUNE_FLOORS_KEY, encode_prune_floors(floors).as_slice())?;
                    }
                    WriteOp::SetPruneLeftover { leftover } => match leftover {
                        Some(leftover) => {
                            chain_meta.insert(
                                PRUNE_LEFTOVER_KEY,
                                encode_prune_leftover(&leftover).as_slice(),
                            )?;
                        }
                        None => {
                            chain_meta.remove(PRUNE_LEFTOVER_KEY)?;
                        }
                    },
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// The row of `key` in a table of encoded rows, decoded.
    fn row<T, E: From<DecodeError> + fmt::Display>(
        &self,
        table: TableDefinition<'_, HashKey, &[u8]>,
        name: &'static str,
        key: &[u8; 32],
        decode: impl FnOnce(&mut Reader<'_>) -> Result<T, E>,
    ) -> Option<T> {
        or_abort(name, self.try_row(table, key)).map(|bytes| decoded(name, &bytes, decode))
    }

    fn try_row(
        &self,
        table: TableDefinition<'_, HashKey, &[u8]>,
        key: &[u8; 32],
    ) -> Result<Option<Vec<u8>>, redb::Error> {
        let table = self.database.begin_read()?.open_table(table)?;
        Ok(table.get(key)?.map(|row| row.value().to_vec()))
    }

    /// Both sides of the transaction lookup from one snapshot.
    fn transaction_tables(&self) -> (EntryTable, BodyTable) {
        let read = or_abort("txs", self.database.begin_read());
        (
            or_abort("txs", read.open_table(TXS)),
            or_abort("tx_bodies", read.open_table(TX_BODIES)),
        )
    }

    /// Keep the guard for the caller so an entry check need not copy signature bytes.
    fn entry(&self, entry: &TxListEntry) -> Option<AccessGuard<'static, &'static [u8]>> {
        let read = or_abort("txs", self.database.begin_read());
        let txs = or_abort("txs", read.open_table(TXS));
        or_abort("txs", txs.get(&entry.storage_key()))
    }

    /// The first row of `delayed_transfers` whose key is `from` or after it, as its bytes.
    fn try_first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Result<Option<DelayedTransferRowBytes>, redb::Error> {
        let table = self.database.begin_read()?.open_table(DELAYED_TRANSFERS)?;
        // The table is ordered by its key bytes, which order as the keys do.
        let mut rows = table.range::<&[u8; DELAYED_TRANSFER_KEY_BYTES]>(&from.to_bytes()..)?;
        Ok(match rows.next() {
            None => None,
            Some(row) => {
                let (key, delayed_transfer) = row?;
                Some((*key.value(), delayed_transfer.value().to_vec()))
            }
        })
    }

    fn try_next_delayed_sequence_number(&self) -> Result<Option<u64>, redb::Error> {
        let table = self.database.begin_read()?.open_table(DELAYED_META)?;
        Ok(table.get(NEXT_SEQUENCE_NUMBER_KEY)?.map(|row| row.value()))
    }

    /// The body of each of `tx_hashes` in one read transaction.
    fn try_map_bodies<T>(
        read: &ReadTransaction,
        tx_hashes: &[TxHash],
        map: impl Fn(TxHash, TxBody) -> T,
    ) -> Result<Vec<Option<T>>, redb::Error> {
        let tx_bodies = read.open_table(TX_BODIES)?;
        let mut bodies = Vec::with_capacity(tx_hashes.len());
        for &tx_hash in tx_hashes {
            let body = tx_bodies
                .get(tx_hash.as_bytes())?
                .map(|row| or_abort("tx_bodies", decode_exact(row.value())));
            bodies.push(body.map(|body| map(tx_hash, body)));
        }
        Ok(bodies)
    }

    fn try_headers(&self) -> Result<Vec<(BlockHash, StoredHeader)>, redb::Error> {
        let table = self.database.begin_read()?.open_table(HEADERS)?;
        let mut rows = Vec::new();
        for row in table.iter()? {
            let (block_hash, stored) = row?;
            rows.push((
                BlockHash::from(*block_hash.value()),
                decoded("headers", stored.value(), decode_stored_header),
            ));
        }
        Ok(rows)
    }

    /// Each entry of `transfer_status` of `tx_hash`, with its block's hash and its bytes, in
    /// the order of the hashes.
    fn try_transfer_status(
        &self,
        tx_hash: TxHash,
    ) -> Result<Vec<(BlockHash, Vec<u8>)>, redb::Error> {
        let table = self.database.begin_read()?.open_table(TRANSFER_STATUS)?;
        let first = transfer_status_key(tx_hash, BlockHash::from([0; 32]));
        let last = transfer_status_key(tx_hash, BlockHash::from([0xff; 32]));
        let mut entries = Vec::new();
        for row in table.range::<&[u8; TRANSFER_STATUS_KEY_BYTES]>(&first..=&last)? {
            let (key, entry) = row?;
            let (_, block_hash) = key.value().split_at(32);
            let block_hash: [u8; 32] = block_hash
                .try_into()
                .expect("a key of 64 bytes ends with a block hash of 32");
            entries.push((BlockHash::from(block_hash), entry.value().to_vec()));
        }
        Ok(entries)
    }

    fn try_blocks_including(&self, tx_hash: TxHash) -> Result<Vec<(BlockHash, u32)>, redb::Error> {
        let table = self.database.begin_read()?.open_multimap_table(TX_BLOCKS)?;
        let mut blocks = Vec::new();
        for inclusion in table.get(tx_hash.as_bytes())? {
            let inclusion = inclusion?;
            let (hash, position) = inclusion.value();
            blocks.push((BlockHash::from(*hash), position));
        }
        Ok(blocks)
    }

    fn try_main_chain_at(&self, height: Height) -> Result<Option<BlockHash>, redb::Error> {
        let table = self.database.begin_read()?.open_table(MAIN_CHAIN)?;
        Ok(table
            .get(height.0)?
            .map(|row| BlockHash::from(*row.value())))
    }

    fn try_head(&self) -> Result<Option<Vec<u8>>, redb::Error> {
        let table = self.database.begin_read()?.open_table(CHAIN_META)?;
        Ok(table.get(HEAD_KEY)?.map(|row| row.value().to_vec()))
    }

    fn try_checkpoint(&self, last_height: Height) -> Result<Option<Vec<u8>>, redb::Error> {
        let table = self.database.begin_read()?.open_table(CHECKPOINTS)?;
        Ok(table.get(last_height.0)?.map(|row| row.value().to_vec()))
    }

    fn try_checkpoint_heights(&self) -> Result<Vec<Height>, redb::Error> {
        let table = self.database.begin_read()?.open_table(CHECKPOINTS)?;
        let mut heights = Vec::new();
        // The table is ordered by its key, the height.
        for row in table.iter()? {
            heights.push(Height(row?.0.value()));
        }
        Ok(heights)
    }

    /// The `chain_meta` row at `key`.
    fn try_chain_meta_row(&self, key: &str) -> Result<Option<Vec<u8>>, redb::Error> {
        let table = self.database.begin_read()?.open_table(CHAIN_META)?;
        Ok(table.get(key)?.map(|row| row.value().to_vec()))
    }

    fn try_latest_chain_proof(&self) -> Result<Option<Vec<u8>>, redb::Error> {
        let table = self.database.begin_read()?.open_table(CHAIN_META)?;
        Ok(table
            .get(LATEST_CHAIN_PROOF_KEY)?
            .map(|row| row.value().to_vec()))
    }

    fn try_peer_scores(&self) -> Result<Vec<(String, u8)>, redb::Error> {
        let table = self.database.begin_read()?.open_table(PEER_SCORES)?;
        let mut scores = Vec::new();
        for row in table.iter()? {
            let (ip, score) = row?;
            scores.push((ip.value().to_owned(), score.value()));
        }
        Ok(scores)
    }
}

impl StateStorage for RedbStorage {
    fn account(&self, address: Address) -> AccountRecord {
        self.row(ACCOUNTS, "accounts", address.as_bytes(), decode_account)
            .unwrap_or_default()
    }

    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.row(
            ACCOUNT_POLICY_STATES,
            "account_policy_states",
            address.as_bytes(),
            AccountPolicyState::decode_from,
        )
    }

    fn watcher(&self, address: Address) -> WatcherState {
        self.row(
            WATCHER_HISTORY,
            "watcher_history",
            address.as_bytes(),
            WatcherState::decode_from,
        )
        .unwrap_or_default()
    }

    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        or_abort("delayed_transfers", self.try_first_delayed_transfer(from)).map(|(key, row)| {
            (
                DelayedTransferKey::from_bytes(key),
                decoded("delayed_transfers", &row, DelayedTransfer::decode_from),
            )
        })
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        // The counter with no row is 0, where it starts: that is the rule, and no substitute
        // for a missing value.
        or_abort("delayed_meta", self.try_next_delayed_sequence_number()).unwrap_or(0)
    }
}

impl Storage for RedbStorage {
    fn write(&mut self, ops: Vec<WriteOp>) {
        let written = self
            .connect_write_durations
            .timed(ops, |ops| self.try_write(ops));
        or_abort("a write", written);
    }

    fn tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        let (txs, bodies) = self.transaction_tables();
        let keys = TxListEntry::storage_keys(tx_hash);
        let mut rows = or_abort(
            "txs",
            txs.range::<&[u8; 2 * DIGEST_BYTES]>(keys.start()..=keys.end()),
        );
        let authorization = rows.find_map(|row| {
            let (_, bytes) = or_abort("txs", row);
            signatures(bytes.value())
        })?;
        Some(Transaction {
            body: required_body(&bodies, tx_hash),
            authorization,
        })
    }

    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction> {
        let (txs, bodies) = self.transaction_tables();
        let row = or_abort("txs", txs.get(&entry.storage_key()))?;
        signed_copy(&bodies, entry.tx_hash, row.value())
    }

    fn tx_body(&self, tx_hash: TxHash) -> Option<TxBody> {
        self.row(
            TX_BODIES,
            "tx_bodies",
            tx_hash.as_bytes(),
            TxBody::decode_from,
        )
    }

    /// One read transaction for all of `tx_hashes`.
    fn tx_bodies(&self, tx_hashes: &[TxHash]) -> Vec<Option<TxBody>> {
        let read = or_abort("reading bodies", self.database.begin_read());
        or_abort(
            "tx_bodies",
            Self::try_map_bodies(&read, tx_hashes, |_, body| body),
        )
    }

    fn block_bodies(
        &self,
        tx_hashes: &[TxHash],
        canonical: Option<BlockHash>,
    ) -> Vec<Option<BlockBody>> {
        let read = or_abort("reading block bodies", self.database.begin_read());
        let status =
            canonical.map(|_| or_abort("transfer_status", read.open_table(TRANSFER_STATUS)));
        let bodies = Self::try_map_bodies(&read, tx_hashes, |tx_hash, body| {
            BlockBody::new(body, canonical, |hash| {
                let table = status
                    .as_ref()
                    .expect("canonical read opens transfer_status");
                let key = transfer_status_key(tx_hash, hash);
                or_abort("transfer_status", table.get(&key)).is_some_and(|row| {
                    matches!(
                        decoded(
                            "transfer_status",
                            row.value(),
                            TransferStatusEntry::decode_from
                        ),
                        TransferStatusEntry::Requested { .. }
                    )
                })
            })
        });
        or_abort("tx_bodies", bodies)
    }

    fn has_tx(&self, tx_hash: TxHash) -> bool {
        let read = or_abort("tx_bodies", self.database.begin_read());
        let bodies = or_abort("tx_bodies", read.open_table(TX_BODIES));
        or_abort("tx_bodies", bodies.get(tx_hash.as_bytes())).is_some()
    }

    fn has_entry(&self, entry: &TxListEntry) -> bool {
        self.entry(entry).is_some()
    }

    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash> {
        proven_mark(self.entry(entry)?.value())
    }

    fn required_proof(&self, entry: &TxListEntry) -> Option<BlockHash> {
        let row = self
            .entry(entry)
            .expect("a stored block has every listed entry");
        proven_mark(row.value())
    }

    /// Read only the bodies and check each listed key, without decoding signatures.
    fn listed_bodies(&self, entries: &[&TxListEntry]) -> Vec<Option<TxBody>> {
        let (txs, bodies) = self.transaction_tables();
        entries
            .iter()
            .map(|entry| {
                or_abort("txs", txs.get(&entry.storage_key()))?;
                Some(required_body(&bodies, entry.tx_hash))
            })
            .collect()
    }

    fn stored_copy(&self, entry: &TxListEntry) -> Option<Transaction> {
        let (txs, bodies) = self.transaction_tables();
        required_copy(&txs, &bodies, entry)
    }

    fn block_copies(&self, block_hash: BlockHash) -> Option<Vec<Transaction>> {
        let entries = self.block_txs(block_hash)?;
        let (txs, bodies) = self.transaction_tables();
        entries
            .iter()
            .map(|entry| required_copy(&txs, &bodies, entry))
            .collect()
    }

    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.row(
            HEADERS,
            "headers",
            block_hash.as_bytes(),
            decode_stored_header,
        )
    }

    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow> {
        self.row(
            AUX_POWS,
            "aux_pows",
            block_hash.as_bytes(),
            AuxPow::decode_from,
        )
    }

    fn headers(&self) -> Vec<(BlockHash, StoredHeader)> {
        or_abort("headers", self.try_headers())
    }

    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>> {
        self.row(
            BLOCK_TXS,
            "block_txs",
            block_hash.as_bytes(),
            decode_tx_list,
        )
    }

    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)> {
        or_abort("tx_blocks", self.try_blocks_including(tx_hash))
    }

    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)> {
        let read = or_abort("main_chain", self.database.begin_read());
        let table = or_abort("main_chain", read.open_table(MAIN_CHAIN));
        or_abort("main_chain", table.range::<u64>(..)).map(|row| {
            let (height, hash) = or_abort("main_chain", row);
            (Height(height.value()), BlockHash::from(*hash.value()))
        })
    }

    fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        or_abort("main_chain", self.try_main_chain_at(height))
    }

    fn head(&self) -> Option<ChainHead> {
        or_abort("chain_meta", self.try_head())
            .map(|bytes| decoded("chain_meta", &bytes, decode_chain_head))
    }

    fn block_undo(&self, block_hash: BlockHash) -> Option<BlockUndo> {
        self.row(
            BLOCK_UNDO,
            "block_undo",
            block_hash.as_bytes(),
            decode_block_undo,
        )
    }

    fn block_signer_keys(&self, block_hash: BlockHash) -> Option<Vec<SignerKeys>> {
        self.row(
            BLOCK_SIGNER_KEYS,
            "block_signer_keys",
            block_hash.as_bytes(),
            decode_block_signer_keys,
        )
    }

    fn block_releases(&self, block_hash: BlockHash) -> Option<Vec<ReleaseListEntry>> {
        self.row(
            BLOCK_RELEASES,
            "block_releases",
            block_hash.as_bytes(),
            decode_block_releases,
        )
    }

    fn transfer_status(&self, tx_hash: TxHash) -> Vec<(BlockHash, TransferStatusEntry)> {
        or_abort("transfer_status", self.try_transfer_status(tx_hash))
            .into_iter()
            .map(|(block_hash, bytes)| {
                (
                    block_hash,
                    decoded("transfer_status", &bytes, TransferStatusEntry::decode_from),
                )
            })
            .collect()
    }

    fn peer_scores(&self) -> Vec<(IpAddr, u8)> {
        or_abort("peer_scores", self.try_peer_scores())
            .into_iter()
            .map(|(ip, score)| (or_abort("peer_scores", ip.parse()), score))
            .collect()
    }

    fn proven_range(&self, after: BlockHash) -> Option<ProvenRange> {
        self.row(
            PROVEN_RANGES,
            "proven_ranges",
            after.as_bytes(),
            ProvenRange::decode_from,
        )
    }

    fn block_records(&self, block_hash: BlockHash) -> Option<Vec<AuthorizationRecord>> {
        self.row(
            BLOCK_RECORDS,
            "block_records",
            block_hash.as_bytes(),
            decode_block_records,
        )
    }

    fn checkpoint(&self, last_height: Height) -> Option<ChainProof> {
        or_abort("checkpoints", self.try_checkpoint(last_height))
            .map(|bytes| or_abort("checkpoints", decode_exact(&bytes)))
    }

    fn checkpoint_heights(&self) -> Vec<Height> {
        or_abort("checkpoints", self.try_checkpoint_heights())
    }

    fn prune_floors(&self) -> PruneFloors {
        // No row is the start, where a node that never pruned is: that is the rule, and no
        // substitute for a missing value.
        or_abort("chain_meta", self.try_chain_meta_row(PRUNE_FLOORS_KEY))
            .map(|bytes| decoded("chain_meta", &bytes, decode_prune_floors))
            .unwrap_or_default()
    }

    fn prune_leftover(&self) -> Option<PruneLeftover> {
        or_abort("chain_meta", self.try_chain_meta_row(PRUNE_LEFTOVER_KEY))
            .map(|bytes| decoded("chain_meta", &bytes, decode_prune_leftover))
    }

    fn chain_proof(&self) -> Option<ChainProof> {
        or_abort("chain_meta", self.try_latest_chain_proof())
            .map(|bytes| or_abort("chain_meta", decode_exact(&bytes)))
    }
}

/// A row of `delayed_transfers` as the file holds it: the key bytes and the row bytes.
type DelayedTransferRowBytes = ([u8; DELAYED_TRANSFER_KEY_BYTES], Vec<u8>);

/// Starts a write whose commit, if synced, also saves which pages of the file are in use. Without
/// that, an open after a crash reads the whole file, however large, to work it out again.
fn begin_write(database: &Database) -> Result<WriteTransaction, redb::Error> {
    let mut transaction = database.begin_write()?;
    transaction.set_quick_repair(true);
    Ok(transaction)
}

fn required_body(bodies: &BodyTable, tx_hash: TxHash) -> TxBody {
    let row =
        or_abort("tx_bodies", bodies.get(tx_hash.as_bytes())).expect("a stored entry has its body");
    or_abort("tx_bodies", decode_exact(row.value()))
}

/// The entry must exist for a stored block. Only a proven mark has no signatures.
fn required_copy(txs: &EntryTable, bodies: &BodyTable, entry: &TxListEntry) -> Option<Transaction> {
    let row = or_abort("txs", txs.get(&entry.storage_key()))
        .expect("a stored block has every listed entry");
    signed_copy(bodies, entry.tx_hash, row.value())
}

fn signed_copy(bodies: &BodyTable, tx_hash: TxHash, bytes: &[u8]) -> Option<Transaction> {
    Some(Transaction {
        body: required_body(bodies, tx_hash),
        authorization: signatures(bytes)?,
    })
}

#[cfg(test)]
#[path = "redb_storage_test.rs"]
pub(crate) mod redb_storage_test;
