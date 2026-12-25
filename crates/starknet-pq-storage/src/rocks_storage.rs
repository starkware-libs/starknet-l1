//! [`Storage`] in a RocksDB database directory.
//!
//! Each table is a column family. A key that is a number is big-endian, so that the order of the
//! keys, which is that of their bytes, is the order of the numbers. `tx_blocks` has a key per
//! block, transaction hash, block hash and position, and nothing under it.
//!
//! One [`Storage::write`] call is one RocksDB batch. The call's changes gather in a
//! `PendingWrite`, through which its later ops read, and go to the database together: as one
//! record of the write-ahead log, whatever number of tables it changes, synced to disk before the
//! call returns. The call is applied whole or not at all, also across a crash, and a crash takes
//! back no call that returned.
//!
//! RocksDB's own transactions are not used: a `TransactionDB` can lose synced writes. When a crash
//! tears the first record of a log file, it keeps that file, and stops at the torn record again at
//! every later open, before the files written since.
//!
//! An open after a crash replays the log up to its last whole record. Damage that the disk does to
//! the log later is outside this promise. RocksDB's checksums find most of it. The replay then ends
//! there too, so the storage opens as it was after an earlier call, which only RocksDB's own `LOG`
//! file tells, or the open fails, if a table's files hold rows from after the damage.
//!
//! A write takes the storage exclusively, so no read ever runs beside one.
//!
//! The trait's reads and writes are infallible. A failure of the database or a row that does not
//! decode leaves nothing to continue on, so the process is aborted.

use core::fmt;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::Path;

use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, DB, DBCompressionType,
    DBPinnableSlice, Direction, IteratorMode, Options, PrefixRange, ReadOptions, WriteBatch,
    WriteOptions,
};
use starknet_pq_ledger_core::encoding::{Decode, DecodeError, Encode, Reader};
use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{
    AccountPolicyState, AccountRecord, DELAYED_TRANSFER_KEY_BYTES, DelayedTransfer,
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
    ACCOUNT_POLICY_STATES, ACCOUNTS, AUX_POWS, BLOCK_RECORDS, BLOCK_RELEASES, BLOCK_SIGNER_KEYS,
    BLOCK_TXS, BLOCK_UNDO, CHAIN_META, CHECKPOINTS, DELAYED_META, DELAYED_TRANSFERS,
    FORMAT_VERSION_KEY, HEAD_KEY, HEADERS, LATEST_CHAIN_PROOF_KEY, MAIN_CHAIN, NETWORK_PARAMS_KEY,
    NEXT_SEQUENCE_NUMBER_KEY, PEER_SCORES, PROVEN_RANGES, PRUNE_FLOORS_KEY, PRUNE_LEFTOVER_KEY,
    TABLES, TRANSFER_STATUS, TX_BLOCKS, TX_BODIES, TXS, WATCHER_HISTORY,
};
use crate::table_rows::{
    decode_account, decode_block_records, decode_block_releases, decode_block_signer_keys,
    decode_block_undo, decode_chain_head, decode_prune_floors, decode_prune_leftover,
    decode_stored_header, decode_tx_list, encode_account, encode_authorization,
    encode_block_records, encode_block_releases, encode_block_signer_keys, encode_block_undo,
    encode_chain_head, encode_prune_floors, encode_prune_leftover, encode_stored_header,
    encode_tx_list, score_key,
};

/// The file that says which of its files a RocksDB database is made of. It is there from the
/// creation on, before any file of rows.
const CURRENT_FILE: &str = "CURRENT";

const MIB: usize = 1 << 20;
/// The most bytes of the tables' files kept in memory, their indexes and filters included.
const CACHE_MAX_BYTES: usize = 256 * MIB;
/// The most bytes of written rows kept in memory until they go to the tables' files.
const WRITE_BUFFERS_MAX_BYTES: usize = 128 * MIB;
/// The most bytes of the write-ahead log, which an open replays.
const WRITE_AHEAD_LOG_MAX_BYTES: u64 = 256 << 20;
/// The most files of the database kept open at once, below a process's usual limit of 1024.
const MAX_OPEN_FILES: i32 = 512;
/// The size at which RocksDB starts a new `LOG`, the text file it reports its work in, and how
/// many of these files it keeps.
const LOG_FILE_MAX_BYTES: usize = 16 * MIB;
const MAX_LOG_FILES: usize = 4;

/// Why a database directory could not be opened.
#[derive(Debug)]
pub enum OpenError {
    /// The database could not be created or opened: an I/O error, a damaged database, or one that
    /// another process holds open.
    Database(rocksdb::Error),
    /// The marker of the format is another one, or absent (empty `found`).
    FormatVersion { found: Vec<u8> },
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "{error}"),
            Self::FormatVersion { found } => write!(
                formatter,
                "the storage has an incompatible format marker {found:?}, this build reads version \
                 {FORMAT_VERSION}"
            ),
        }
    }
}

impl std::error::Error for OpenError {}

/// The tables in a RocksDB database directory.
#[derive(Debug)]
pub struct RocksStorage {
    database: DB,
    connect_write_durations: ConnectWriteDurations,
}

impl DiskStorage for RocksStorage {
    const ENGINE: StorageEngine = StorageEngine::RocksDb;

    type OpenError = OpenError;

    fn open(path: impl AsRef<Path>) -> Result<Self, OpenError> {
        let path = path.as_ref();
        let mut options = database_options();
        if path.join(CURRENT_FILE).try_exists().unwrap_or(true) {
            let tables = DB::list_cf(&options, path).map_err(OpenError::Database)?;
            // Only read, so a database that is refused keeps its data as it is, and only RocksDB's
            // own `LOG` files change: the open below creates the tables that are missing.
            let database = DB::open_cf_for_read_only(&options, path, &tables, false)
                .map_err(OpenError::Database)?;
            check_format(&database, &tables)?;
        } else {
            options.create_if_missing(!holds_row_files(path));
        }
        let cache = Cache::new_lru_cache(CACHE_MAX_BYTES);
        let tables = TABLES.map(|table| ColumnFamilyDescriptor::new(table, table_options(&cache)));
        let database =
            DB::open_cf_descriptors(&options, path, tables).map_err(OpenError::Database)?;
        let storage = Self {
            database,
            connect_write_durations: ConnectWriteDurations::default(),
        };
        // Only a new database has no marker yet.
        let marker = format_marker(FORMAT_VERSION);
        storage
            .try_put_if_absent(CHAIN_META, FORMAT_VERSION_KEY.as_bytes(), &marker)
            .map_err(OpenError::Database)?;
        Ok(storage)
    }

    fn connect_write_durations(&self) -> ConnectWriteDurations {
        self.connect_write_durations.clone()
    }

    fn bind_to_network(&mut self, params: &[u8]) -> Result<(), OtherNetwork> {
        let stored = self.try_put_if_absent(CHAIN_META, NETWORK_PARAMS_KEY.as_bytes(), params);
        match or_abort(CHAIN_META, stored) {
            Some(stored) if stored != params => Err(OtherNetwork { stored }),
            _ => Ok(()),
        }
    }
}

impl RocksStorage {
    /// The row of `key` before this call, which stores `row` if there was none.
    fn try_put_if_absent(
        &self,
        table: &'static str,
        key: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, rocksdb::Error> {
        let mut write = PendingWrite::new(self);
        let stored = write.read(table, key, <[u8]>::to_vec)?;
        if stored.is_none() {
            write.insert(table, key, row.to_vec());
            write.commit()?;
        }
        Ok(stored)
    }

    fn table(&self, table: &str) -> &ColumnFamily {
        self.database
            .cf_handle(table)
            .expect("every table is created or opened with the database")
    }

    fn try_write(&self, ops: Vec<WriteOp>) -> Result<(), rocksdb::Error> {
        let mut write = PendingWrite::new(self);
        for op in ops {
            write.apply(op)?;
        }
        write.commit()
    }

    fn try_row(
        &self,
        table: &str,
        key: &[u8],
    ) -> Result<Option<DBPinnableSlice<'_>>, rocksdb::Error> {
        self.database.get_pinned_cf(self.table(table), key)
    }

    fn row_bytes(&self, table: &str, key: &[u8]) -> Option<DBPinnableSlice<'_>> {
        or_abort(table, self.try_row(table, key))
    }

    /// The row of `key` in a table of encoded rows, decoded.
    fn row<T, E: From<DecodeError> + fmt::Display>(
        &self,
        table: &str,
        key: &[u8],
        decode: impl FnOnce(&mut Reader<'_>) -> Result<T, E>,
    ) -> Option<T> {
        self.row_bytes(table, key)
            .map(|row| decoded(table, &row, decode))
    }

    /// The rows of a table, key and value, in the order of the keys, from the first key at or
    /// after `from`.
    fn rows_from(&self, table: &'static str, from: &[u8]) -> impl Iterator<Item = RowBytes> {
        let mode = IteratorMode::From(from, Direction::Forward);
        self.database
            .iterator_cf(self.table(table), mode)
            .map(move |row| or_abort(table, row))
    }

    /// The rows of a table whose keys start with `prefix`, key and value, in the order of the
    /// keys.
    fn rows_of(&self, table: &'static str, prefix: &[u8]) -> impl Iterator<Item = RowBytes> {
        let mut options = ReadOptions::default();
        options.set_iterate_range(PrefixRange(prefix));
        self.database
            .iterator_cf_opt(self.table(table), options, IteratorMode::Start)
            .map(move |row| or_abort(table, row))
    }

    /// The body of a stored entry, which must exist.
    fn required_body(&self, tx_hash: TxHash) -> TxBody {
        self.tx_body(tx_hash).expect("a stored entry has its body")
    }

    /// Whether the block `block_hash` requested the delayed transfer of `tx_hash`.
    fn is_requested_in(&self, tx_hash: TxHash, block_hash: BlockHash) -> bool {
        let entry = self.row(
            TRANSFER_STATUS,
            &transfer_status_key(tx_hash, block_hash),
            TransferStatusEntry::decode_from,
        );
        matches!(entry, Some(TransferStatusEntry::Requested { .. }))
    }
}

impl StateStorage for RocksStorage {
    fn account(&self, address: Address) -> AccountRecord {
        self.row(ACCOUNTS, address.as_bytes(), decode_account)
            .unwrap_or_default()
    }

    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.row(
            ACCOUNT_POLICY_STATES,
            address.as_bytes(),
            AccountPolicyState::decode_from,
        )
    }

    fn watcher(&self, address: Address) -> WatcherState {
        self.row(
            WATCHER_HISTORY,
            address.as_bytes(),
            WatcherState::decode_from,
        )
        .unwrap_or_default()
    }

    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        let (key, row) = self.rows_from(DELAYED_TRANSFERS, &from.to_bytes()).next()?;
        let key: [u8; DELAYED_TRANSFER_KEY_BYTES] = fixed(DELAYED_TRANSFERS, &key);
        Some((
            DelayedTransferKey::from_bytes(key),
            decoded(DELAYED_TRANSFERS, &row, DelayedTransfer::decode_from),
        ))
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        // The counter with no row is 0, where it starts: that is the rule, and no substitute
        // for a missing value.
        self.row_bytes(DELAYED_META, NEXT_SEQUENCE_NUMBER_KEY.as_bytes())
            .map_or(0, |row| u64::from_be_bytes(fixed(DELAYED_META, &row)))
    }
}

impl Storage for RocksStorage {
    fn write(&mut self, ops: Vec<WriteOp>) {
        let written = self
            .connect_write_durations
            .timed(ops, |ops| self.try_write(ops));
        or_abort("a write", written);
    }

    fn tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        let authorization = self
            .rows_of(TXS, tx_hash.as_bytes())
            .find_map(|(_, row)| signatures(&row))?;
        Some(Transaction {
            body: self.required_body(tx_hash),
            authorization,
        })
    }

    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction> {
        let row = self.row_bytes(TXS, &entry.storage_key())?;
        Some(Transaction {
            body: self.required_body(entry.tx_hash),
            authorization: signatures(&row)?,
        })
    }

    fn tx_body(&self, tx_hash: TxHash) -> Option<TxBody> {
        self.row(TX_BODIES, tx_hash.as_bytes(), TxBody::decode_from)
    }

    /// Looks up one entry of the status index per body, not all of a transaction's.
    fn block_bodies(
        &self,
        tx_hashes: &[TxHash],
        canonical: Option<BlockHash>,
    ) -> Vec<Option<BlockBody>> {
        tx_hashes
            .iter()
            .map(|&tx_hash| {
                let body = self.tx_body(tx_hash)?;
                Some(BlockBody::new(body, canonical, |block_hash| {
                    self.is_requested_in(tx_hash, block_hash)
                }))
            })
            .collect()
    }

    fn has_tx(&self, tx_hash: TxHash) -> bool {
        self.row_bytes(TX_BODIES, tx_hash.as_bytes()).is_some()
    }

    fn has_entry(&self, entry: &TxListEntry) -> bool {
        self.row_bytes(TXS, &entry.storage_key()).is_some()
    }

    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash> {
        proven_mark(&self.row_bytes(TXS, &entry.storage_key())?)
    }

    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.row(HEADERS, block_hash.as_bytes(), decode_stored_header)
    }

    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow> {
        self.row(AUX_POWS, block_hash.as_bytes(), AuxPow::decode_from)
    }

    fn headers(&self) -> Vec<(BlockHash, StoredHeader)> {
        self.rows_from(HEADERS, &[])
            .map(|(block_hash, stored)| {
                (
                    BlockHash::from(fixed::<32>(HEADERS, &block_hash)),
                    decoded(HEADERS, &stored, decode_stored_header),
                )
            })
            .collect()
    }

    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>> {
        self.row(BLOCK_TXS, block_hash.as_bytes(), decode_tx_list)
    }

    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)> {
        self.rows_of(TX_BLOCKS, tx_hash.as_bytes())
            .map(|(key, _)| {
                let key: [u8; TX_BLOCK_KEY_BYTES] = fixed(TX_BLOCKS, &key);
                let (block_hash, position) = key[32..].split_at(32);
                (
                    BlockHash::from(fixed::<32>(TX_BLOCKS, block_hash)),
                    u32::from_be_bytes(fixed(TX_BLOCKS, position)),
                )
            })
            .collect()
    }

    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)> {
        self.rows_from(MAIN_CHAIN, &[]).map(|(height, block_hash)| {
            (
                Height(u64::from_be_bytes(fixed(MAIN_CHAIN, &height))),
                BlockHash::from(fixed::<32>(MAIN_CHAIN, &block_hash)),
            )
        })
    }

    fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        self.row_bytes(MAIN_CHAIN, &height_key(height))
            .map(|row| BlockHash::from(fixed::<32>(MAIN_CHAIN, &row)))
    }

    fn head(&self) -> Option<ChainHead> {
        self.row(CHAIN_META, HEAD_KEY.as_bytes(), decode_chain_head)
    }

    fn block_undo(&self, block_hash: BlockHash) -> Option<BlockUndo> {
        self.row(BLOCK_UNDO, block_hash.as_bytes(), decode_block_undo)
    }

    fn block_signer_keys(&self, block_hash: BlockHash) -> Option<Vec<SignerKeys>> {
        self.row(
            BLOCK_SIGNER_KEYS,
            block_hash.as_bytes(),
            decode_block_signer_keys,
        )
    }

    fn block_releases(&self, block_hash: BlockHash) -> Option<Vec<ReleaseListEntry>> {
        self.row(BLOCK_RELEASES, block_hash.as_bytes(), decode_block_releases)
    }

    fn transfer_status(&self, tx_hash: TxHash) -> Vec<(BlockHash, TransferStatusEntry)> {
        self.rows_of(TRANSFER_STATUS, tx_hash.as_bytes())
            .map(|(key, entry)| {
                let key: [u8; TRANSFER_STATUS_KEY_BYTES] = fixed(TRANSFER_STATUS, &key);
                (
                    BlockHash::from(fixed::<32>(TRANSFER_STATUS, &key[32..])),
                    decoded(TRANSFER_STATUS, &entry, TransferStatusEntry::decode_from),
                )
            })
            .collect()
    }

    fn peer_scores(&self) -> Vec<(IpAddr, u8)> {
        self.rows_from(PEER_SCORES, &[])
            .map(|(ip, score)| {
                let ip = or_abort(PEER_SCORES, str::from_utf8(&ip));
                let [score] = fixed(PEER_SCORES, &score);
                (or_abort(PEER_SCORES, ip.parse()), score)
            })
            .collect()
    }

    fn proven_range(&self, after: BlockHash) -> Option<ProvenRange> {
        self.row(PROVEN_RANGES, after.as_bytes(), ProvenRange::decode_from)
    }

    fn block_records(&self, block_hash: BlockHash) -> Option<Vec<AuthorizationRecord>> {
        self.row(BLOCK_RECORDS, block_hash.as_bytes(), decode_block_records)
    }

    fn checkpoint(&self, last_height: Height) -> Option<ChainProof> {
        self.row(
            CHECKPOINTS,
            &height_key(last_height),
            ChainProof::decode_from,
        )
    }

    fn checkpoint_heights(&self) -> Vec<Height> {
        // Of the keys alone: the value of a row is a whole proof.
        let mut rows = self.database.raw_iterator_cf(self.table(CHECKPOINTS));
        rows.seek_to_first();
        let mut heights = Vec::new();
        while let Some(height) = rows.key() {
            heights.push(Height(u64::from_be_bytes(fixed(CHECKPOINTS, height))));
            rows.next();
        }
        or_abort(CHECKPOINTS, rows.status());
        heights
    }

    fn prune_floors(&self) -> PruneFloors {
        // No row is the start, where a node that never pruned is: that is the rule, and no
        // substitute for a missing value.
        self.row(CHAIN_META, PRUNE_FLOORS_KEY.as_bytes(), decode_prune_floors)
            .unwrap_or_default()
    }

    fn prune_leftover(&self) -> Option<PruneLeftover> {
        self.row(
            CHAIN_META,
            PRUNE_LEFTOVER_KEY.as_bytes(),
            decode_prune_leftover,
        )
    }

    fn chain_proof(&self) -> Option<ChainProof> {
        self.row(
            CHAIN_META,
            LATEST_CHAIN_PROOF_KEY.as_bytes(),
            ChainProof::decode_from,
        )
    }
}

/// The changes one write has made so far, over the rows stored before it. An op reads through
/// it, so it sees what the ops before it changed. The database holds none of them until
/// [`PendingWrite::commit`]: dropped before, for example by a panic, the write changes nothing.
struct PendingWrite<'a> {
    storage: &'a RocksStorage,
    /// By table, then by key: the row to store, or `None` for a row to remove.
    changes: BTreeMap<&'static str, BTreeMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl<'a> PendingWrite<'a> {
    const fn new(storage: &'a RocksStorage) -> Self {
        Self {
            storage,
            changes: BTreeMap::new(),
        }
    }

    fn apply(&mut self, op: WriteOp) -> Result<(), rocksdb::Error> {
        match op {
            WriteOp::PutTx {
                transaction,
                tx_hash,
            } => {
                let (entry, body, authorization) =
                    StoredAuthorization::from_transaction(tx_hash, transaction);
                let key = entry.storage_key();
                if self
                    .read(TXS, &key, proven_mark)?
                    .is_none_or(|mark| mark.is_some())
                {
                    if !self.has_row(TX_BODIES, tx_hash.as_bytes())? {
                        self.insert(TX_BODIES, tx_hash.as_bytes(), body.encode());
                    }
                    self.insert(TXS, &key, encode_authorization(&authorization));
                }
            }
            WriteOp::MarkProven { entry, after } => {
                let key = entry.storage_key();
                let mark = self
                    .read(TXS, &key, proven_mark)?
                    .expect("a covered entry is stored with its block");
                if mark.is_none() {
                    let mark = StoredAuthorization::Proven(after);
                    self.insert(TXS, &key, encode_authorization(&mark));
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
                        if !self.has_row(TX_BODIES, hash)? {
                            self.insert(TX_BODIES, hash, body.encode());
                        }
                        if !self.has_row(TXS, &key)? {
                            self.insert(TXS, &key, encode_authorization(&authorization));
                        }
                    } else {
                        assert!(
                            self.has_row(TX_BODIES, hash)? && self.has_row(TXS, &key)?,
                            "a block must supply each body and entry it does not reuse"
                        );
                    }
                    let position =
                        u32::try_from(index).expect("the block transaction count fits u32");
                    self.insert(
                        TX_BLOCKS,
                        &tx_block_key(entry.tx_hash, block_hash, position),
                        Vec::new(),
                    );
                    tx_list.push(entry);
                }
                if let Some(aux_pow) = aux_pow {
                    self.insert(AUX_POWS, block_hash.as_bytes(), aux_pow.encode());
                }
                self.insert(
                    HEADERS,
                    block_hash.as_bytes(),
                    encode_stored_header(&stored),
                );
                self.insert(BLOCK_TXS, block_hash.as_bytes(), encode_tx_list(&tx_list));
            }
            WriteOp::SetBlockStatus { block_hash, status } => {
                let stored = self.read(HEADERS, block_hash.as_bytes(), |row| {
                    decoded(HEADERS, row, decode_stored_header)
                })?;
                if let Some(stored) = stored {
                    let stored = StoredHeader { status, ..stored };
                    self.insert(
                        HEADERS,
                        block_hash.as_bytes(),
                        encode_stored_header(&stored),
                    );
                }
            }
            WriteOp::ConnectHead { head } => {
                self.insert(
                    MAIN_CHAIN,
                    &height_key(head.height),
                    head.hash.as_bytes().to_vec(),
                );
                self.insert(CHAIN_META, HEAD_KEY.as_bytes(), encode_chain_head(&head));
            }
            WriteOp::DisconnectHead { new_head } => {
                self.remove(MAIN_CHAIN, &height_key(new_head.height + 1));
                self.insert(
                    CHAIN_META,
                    HEAD_KEY.as_bytes(),
                    encode_chain_head(&new_head),
                );
            }
            WriteOp::PutStateRow(row) => self.put_state_row(row),
            WriteOp::PutBlockUndo { block_hash, undo } => {
                self.insert(BLOCK_UNDO, block_hash.as_bytes(), encode_block_undo(&undo));
            }
            WriteOp::DeleteBlockUndo { block_hash } => {
                self.remove(BLOCK_UNDO, block_hash.as_bytes());
            }
            WriteOp::PutBlockSignerKeys {
                block_hash,
                signer_keys,
            } => {
                self.insert(
                    BLOCK_SIGNER_KEYS,
                    block_hash.as_bytes(),
                    encode_block_signer_keys(&signer_keys),
                );
            }
            WriteOp::DeleteBlockSignerKeys { block_hash } => {
                self.remove(BLOCK_SIGNER_KEYS, block_hash.as_bytes());
            }
            WriteOp::PutBlockReleases {
                block_hash,
                releases,
            } => {
                self.insert(
                    BLOCK_RELEASES,
                    block_hash.as_bytes(),
                    encode_block_releases(&releases),
                );
            }
            WriteOp::DeleteBlockReleases { block_hash } => {
                self.remove(BLOCK_RELEASES, block_hash.as_bytes());
            }
            WriteOp::PutTransferStatus {
                tx_hash,
                block_hash,
                entry,
            } => {
                self.insert(
                    TRANSFER_STATUS,
                    &transfer_status_key(tx_hash, block_hash),
                    entry.encode(),
                );
            }
            WriteOp::DeleteTransferStatus {
                tx_hash,
                block_hash,
            } => {
                self.remove(TRANSFER_STATUS, &transfer_status_key(tx_hash, block_hash));
            }
            WriteOp::PutScore { ip, score } => {
                self.insert(PEER_SCORES, score_key(ip).as_bytes(), vec![score]);
            }
            WriteOp::DeleteScore { ip } => {
                self.remove(PEER_SCORES, score_key(ip).as_bytes());
            }
            WriteOp::PutProvenRange { range } => {
                self.insert(PROVEN_RANGES, range.after.as_bytes(), range.encode());
            }
            WriteOp::DeleteProvenRange { after } => {
                self.remove(PROVEN_RANGES, after.as_bytes());
            }
            WriteOp::PutBlockRecords {
                block_hash,
                records,
            } => {
                self.insert(
                    BLOCK_RECORDS,
                    block_hash.as_bytes(),
                    encode_block_records(&records),
                );
            }
            WriteOp::DeleteBlockRecords { block_hash } => {
                self.remove(BLOCK_RECORDS, block_hash.as_bytes());
            }
            WriteOp::PutCheckpoint { chain_proof } => {
                self.insert(
                    CHECKPOINTS,
                    &height_key(chain_proof.last_height),
                    chain_proof.encode(),
                );
            }
            WriteOp::DeleteCheckpoint { last_height } => {
                self.remove(CHECKPOINTS, &height_key(last_height));
            }
            WriteOp::PutChainProof { chain_proof } => {
                self.insert(
                    CHAIN_META,
                    LATEST_CHAIN_PROOF_KEY.as_bytes(),
                    chain_proof.encode(),
                );
            }
            WriteOp::DeleteChainProof => {
                self.remove(CHAIN_META, LATEST_CHAIN_PROOF_KEY.as_bytes());
            }
            WriteOp::PruneBlock {
                block_hash,
                undo,
                list,
            } => {
                // A row that is not there is no change: an earlier pass, or a reorg, took it.
                if undo {
                    self.remove(BLOCK_UNDO, block_hash.as_bytes());
                }
                if list {
                    self.remove(BLOCK_TXS, block_hash.as_bytes());
                }
            }
            WriteOp::PruneTxs {
                block_hash,
                first_position,
                listed,
                entries,
                bodies,
            } => {
                // A row that is not there is no change, as above.
                for (position, tx_hash) in (first_position..).zip(listed) {
                    self.remove(TX_BLOCKS, &tx_block_key(tx_hash, block_hash, position));
                }
                for entry in entries {
                    self.remove(TXS, &entry.storage_key());
                }
                for tx_hash in bodies {
                    self.remove(TX_BODIES, tx_hash.as_bytes());
                }
            }
            WriteOp::SetPruneFloors { floors } => {
                self.insert(
                    CHAIN_META,
                    PRUNE_FLOORS_KEY.as_bytes(),
                    encode_prune_floors(floors),
                );
            }
            WriteOp::SetPruneLeftover { leftover } => match leftover {
                Some(leftover) => self.insert(
                    CHAIN_META,
                    PRUNE_LEFTOVER_KEY.as_bytes(),
                    encode_prune_leftover(&leftover),
                ),
                None => self.remove(CHAIN_META, PRUNE_LEFTOVER_KEY.as_bytes()),
            },
        }
        Ok(())
    }

    fn put_state_row(&mut self, row: StateRow) {
        let absent = row.is_absent();
        match row {
            StateRow::Account(address, _) if absent => self.remove(ACCOUNTS, address.as_bytes()),
            StateRow::Account(address, record) => {
                self.insert(ACCOUNTS, address.as_bytes(), encode_account(&record))
            }
            StateRow::AccountPolicyState(address, None) => {
                self.remove(ACCOUNT_POLICY_STATES, address.as_bytes())
            }
            StateRow::AccountPolicyState(address, Some(policy_state)) => self.insert(
                ACCOUNT_POLICY_STATES,
                address.as_bytes(),
                policy_state.encode(),
            ),
            StateRow::Watcher(address, _) if absent => {
                self.remove(WATCHER_HISTORY, address.as_bytes())
            }
            StateRow::Watcher(address, watcher) => {
                self.insert(WATCHER_HISTORY, address.as_bytes(), watcher.encode())
            }
            StateRow::DelayedTransfer(key, None) => self.remove(DELAYED_TRANSFERS, &key.to_bytes()),
            StateRow::DelayedTransfer(key, Some(delayed_transfer)) => self.insert(
                DELAYED_TRANSFERS,
                &key.to_bytes(),
                delayed_transfer.encode(),
            ),
            StateRow::DelayedSequence(_) if absent => {
                self.remove(DELAYED_META, NEXT_SEQUENCE_NUMBER_KEY.as_bytes())
            }
            StateRow::DelayedSequence(next_sequence_number) => self.insert(
                DELAYED_META,
                NEXT_SEQUENCE_NUMBER_KEY.as_bytes(),
                next_sequence_number.to_be_bytes().to_vec(),
            ),
        }
    }

    /// What `read` makes of the row of `key`; `None` if there is no such row.
    fn read<T>(
        &self,
        table: &'static str,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, rocksdb::Error> {
        if let Some(changed) = self.changes.get(table).and_then(|rows| rows.get(key)) {
            return Ok(changed.as_deref().map(read));
        }
        let stored = self.storage.try_row(table, key)?;
        Ok(stored.map(|row| read(&row)))
    }

    fn has_row(&self, table: &'static str, key: &[u8]) -> Result<bool, rocksdb::Error> {
        Ok(self.read(table, key, |_| ())?.is_some())
    }

    fn insert(&mut self, table: &'static str, key: &[u8], row: Vec<u8>) {
        self.change(table, key, Some(row));
    }

    fn remove(&mut self, table: &'static str, key: &[u8]) {
        self.change(table, key, None);
    }

    fn change(&mut self, table: &'static str, key: &[u8], row: Option<Vec<u8>>) {
        self.changes
            .entry(table)
            .or_default()
            .insert(key.to_vec(), row);
    }

    /// Applies every change at once and syncs them to disk. The only place that writes to the
    /// database. A write of peer scores alone, or of the pruning pass alone, is synced too: the
    /// sync is what keeps the writes in order, as the pages of an unsynced log may reach the disk
    /// in any order.
    fn commit(self) -> Result<(), rocksdb::Error> {
        let Self { storage, changes } = self;
        let mut batch = WriteBatch::default();
        for (table, rows) in changes {
            let table = storage.table(table);
            for (key, row) in rows {
                match row {
                    Some(row) => batch.put_cf(table, key, row),
                    None => batch.delete_cf(table, key),
                }
            }
        }
        let mut options = WriteOptions::default();
        options.set_sync(true);
        storage.database.write_opt(batch, &options)
    }
}

/// A row as the database holds it: the key bytes and the row bytes.
type RowBytes = (Box<[u8]>, Box<[u8]>);

/// The bytes of a `tx_blocks` key: a transaction hash, a block hash and a position.
const TX_BLOCK_KEY_BYTES: usize = 32 + 32 + 4;

fn tx_block_key(tx_hash: TxHash, block_hash: BlockHash, position: u32) -> [u8; TX_BLOCK_KEY_BYTES] {
    let mut key = [0; TX_BLOCK_KEY_BYTES];
    key[..32].copy_from_slice(tx_hash.as_bytes());
    key[32..64].copy_from_slice(block_hash.as_bytes());
    key[64..].copy_from_slice(&position.to_be_bytes());
    key
}

const fn height_key(height: Height) -> [u8; 8] {
    height.0.to_be_bytes()
}

/// Key or row bytes of `table`, whose length the table fixes.
fn fixed<const NUM_BYTES: usize>(table: &str, bytes: &[u8]) -> [u8; NUM_BYTES] {
    or_abort(table, bytes.try_into())
}

/// Checks that `database`, whose tables are `tables`, has this build's format marker, or no row at
/// all. The marker is the first row written, so a database without a row is a new one, whose
/// creation a crash may have stopped between two tables.
///
/// # Errors
///
/// The database is in another format than this build's, or could not be read.
fn check_format(database: &DB, tables: &[String]) -> Result<(), OpenError> {
    if let Some(chain_meta) = database.cf_handle(CHAIN_META)
        && let Some(found) = database
            .get_cf(chain_meta, FORMAT_VERSION_KEY.as_bytes())
            .map_err(OpenError::Database)?
    {
        return if found == format_marker(FORMAT_VERSION) {
            Ok(())
        } else {
            Err(OpenError::FormatVersion { found })
        };
    }
    for table in tables {
        let table = database
            .cf_handle(table)
            .expect("the database was opened with these tables");
        let first_row = database.iterator_cf(table, IteratorMode::Start).next();
        if first_row
            .transpose()
            .map_err(OpenError::Database)?
            .is_some()
        {
            return Err(OpenError::FormatVersion { found: Vec::new() });
        }
    }
    Ok(())
}

/// Whether the directory `path` holds files of rows: of a table or of the write-ahead log. Without
/// [`CURRENT_FILE`] RocksDB takes such a directory for an empty one too, creates a database in it
/// and deletes these files. A directory that cannot be read counts as one that holds them.
fn holds_row_files(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.any(|entry| {
            entry.map_or(true, |entry| {
                let path = entry.path();
                path.extension()
                    .is_some_and(|extension| extension == "sst" || extension == "log")
            })
        }),
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

fn database_options() -> Options {
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    // An open fails if an older file of the write-ahead log is missing or cut short, where it
    // would else replay the files after it.
    options.set_track_and_verify_wals_in_manifest(true);
    options.set_db_write_buffer_size(WRITE_BUFFERS_MAX_BYTES);
    options.set_max_total_wal_size(WRITE_AHEAD_LOG_MAX_BYTES);
    options.set_max_open_files(MAX_OPEN_FILES);
    options.set_max_log_file_size(LOG_FILE_MAX_BYTES);
    options.set_keep_log_file_num(MAX_LOG_FILES);
    options
}

fn table_options(cache: &Cache) -> Options {
    let mut blocks = BlockBasedOptions::default();
    blocks.set_block_cache(cache);
    blocks.set_cache_index_and_filter_blocks(true);
    // A block's transactions are looked up before they are stored, and most are new: the
    // filters, of 10 bits a key, answer that without a read of the disk.
    blocks.set_bloom_filter(10.0, false);
    let mut options = Options::default();
    options.set_compression_type(DBCompressionType::Lz4);
    options.set_block_based_table_factory(&blocks);
    options
}

#[cfg(test)]
#[path = "rocks_storage_test.rs"]
mod rocks_storage_test;
