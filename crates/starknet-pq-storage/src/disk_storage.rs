//! [`Storage`] on a [`Database`]: which rows a write stores and removes, and how the rows are read,
//! once for every engine.
//!
//! Each table holds rows of bytes in the order of its keys. A key that is a number is big-endian, so
//! that this is the order of the numbers. `tx_blocks` has a key per block, transaction hash, block
//! hash and position, and nothing under it.
//!
//! One [`Storage::write`] call is one [`Database::commit`]: its changes are worked out first, from
//! what the database holds and what the call's earlier ops changed, then go to the database
//! together, so the call is applied whole or not at all, also across a crash. A write takes the
//! storage exclusively, so no read ever runs beside one.
//!
//! The trait's reads and writes are infallible. A failure of the database or a row that does not
//! decode leaves nothing to continue on, so the process is aborted.

use core::fmt;
use core::ops::Deref;
use std::net::IpAddr;
use std::path::Path;
use std::time::Instant;

use starknet_pq_ledger_core::encoding::{Decode, DecodeError, Encode, Reader, decode_exact};
use starknet_pq_ledger_core::transaction::Transaction;
use starknet_pq_ledger_core::{
    AccountPolicyState, AccountRecord, Authorization, DIGEST_BYTES, DelayedTransfer,
    DelayedTransferKey, RoleLists, TxBody, WatcherState,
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
use tracing::error;

use crate::connect_write_durations::ConnectWriteDurations;
use crate::database::{Changes, Database, KeyedRow};
use crate::table_names::{
    ACCOUNT_POLICY_STATES, ACCOUNTS, AUX_POWS, BLOCK_RECORDS, BLOCK_RELEASES, BLOCK_SIGNER_KEYS,
    BLOCK_TXS, BLOCK_UNDO, CHAIN_META, CHECKPOINTS, DELAYED_META, DELAYED_TRANSFERS, HEAD_KEY,
    HEADERS, LATEST_CHAIN_PROOF_KEY, MAIN_CHAIN, NETWORK_PARAMS_KEY, NEXT_SEQUENCE_NUMBER_KEY,
    PEER_SCORES, PROVEN_RANGES, PRUNE_FLOORS_KEY, PRUNE_LEFTOVER_KEY, TRANSFER_STATUS, TX_BLOCKS,
    TX_BODIES, TXS, WATCHER_HISTORY,
};
use crate::table_rows::{
    decode_account, decode_block_records, decode_block_releases, decode_block_signer_keys,
    decode_block_undo, decode_chain_head, decode_proven_mark, decode_prune_floors,
    decode_prune_leftover, decode_stored_header, decode_tx_list, encode_account,
    encode_authorization, encode_block_records, encode_block_releases, encode_block_signer_keys,
    encode_block_undo, encode_chain_head, encode_prune_floors, encode_prune_leftover,
    encode_stored_header, encode_tx_list, score_key,
};

/// The bytes of a `transfer_status` key: a transaction hash and a block hash.
const TRANSFER_STATUS_KEY_BYTES: usize = 2 * DIGEST_BYTES;

/// The bytes of a `tx_blocks` key: those two hashes and a `u32` position.
const TX_BLOCK_KEY_BYTES: usize = TRANSFER_STATUS_KEY_BYTES + size_of::<u32>();

/// The node's tables in a database on disk, whatever its engine.
#[derive(Debug)]
pub struct DiskStorage<D> {
    pub(crate) database: D,
    connect_write_durations: ConnectWriteDurations,
}

impl<D: Database> DiskStorage<D> {
    /// Opens the database at `path`, creating it with empty tables if it does not exist.
    ///
    /// # Errors
    ///
    /// Those of [`Database::open`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, D::OpenError> {
        D::open(path.as_ref()).map(Self::new)
    }

    pub(crate) fn new(database: D) -> Self {
        Self {
            database,
            connect_write_durations: ConnectWriteDurations::default(),
        }
    }

    /// How long this database's writes that connect a block took: a reader for the process,
    /// to take before the node gets the storage.
    pub fn connect_write_durations(&self) -> ConnectWriteDurations {
        self.connect_write_durations.clone()
    }

    /// Binds the database to a network: the first call stores `params`, the caller's description
    /// of everything a chain depends on that the tables do not hold themselves, and every
    /// later call, on this open or a later one, must give the same bytes.
    ///
    /// # Errors
    ///
    /// The database is bound to other parameters.
    pub fn bind_to_network(&mut self, params: &[u8]) -> Result<(), OtherNetwork> {
        let stored = self
            .row_bytes(CHAIN_META, NETWORK_PARAMS_KEY)
            .map(|stored| stored.to_vec());
        match stored {
            Some(stored) if stored != params => Err(OtherNetwork { stored }),
            Some(_) => Ok(()),
            None => {
                let mut changes = Changes::default();
                changes.insert(CHAIN_META, NETWORK_PARAMS_KEY, params.to_vec());
                or_abort(CHAIN_META, self.database.commit(changes, true));
                Ok(())
            }
        }
    }

    fn try_write(&mut self, ops: Vec<WriteOp>) -> Result<(), D::Error> {
        let must_survive_a_crash = ops.iter().any(WriteOp::must_survive_a_crash);
        let changes = self.collect_changes(ops)?;
        self.database.commit(changes, must_survive_a_crash)
    }

    /// The rows that `ops` store or remove, worked out in their order: an op sees what the ones
    /// before it changed. Only reads the database.
    fn collect_changes(&self, ops: Vec<WriteOp>) -> Result<Changes, D::Error> {
        let mut changes = Changes::default();
        for op in ops {
            match op {
                WriteOp::PutTx {
                    transaction,
                    tx_hash,
                } => {
                    let (entry, body, authorization) =
                        StoredAuthorization::from_transaction(tx_hash, transaction);
                    let key = entry.storage_key();
                    if self
                        .read_after(&changes, TXS, &key, proven_mark)?
                        .is_none_or(|mark| mark.is_some())
                    {
                        if !self.has_row(&changes, TX_BODIES, tx_hash.as_bytes())? {
                            changes.insert(TX_BODIES, tx_hash.as_bytes(), body.encode());
                        }
                        changes.insert(TXS, key, encode_authorization(&authorization));
                    }
                }
                WriteOp::MarkProven { entry, after } => {
                    let key = entry.storage_key();
                    let mark = self
                        .read_after(&changes, TXS, &key, proven_mark)?
                        .expect("a covered entry is stored with its block");
                    if mark.is_none() {
                        let mark = StoredAuthorization::Proven(after);
                        changes.insert(TXS, key, encode_authorization(&mark));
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
                            if !self.has_row(&changes, TX_BODIES, hash)? {
                                changes.insert(TX_BODIES, hash, body.encode());
                            }
                            if !self.has_row(&changes, TXS, &key)? {
                                changes.insert(TXS, key, encode_authorization(&authorization));
                            }
                        } else {
                            assert!(
                                self.has_row(&changes, TX_BODIES, hash)?
                                    && self.has_row(&changes, TXS, &key)?,
                                "a block must supply each body and entry it does not reuse"
                            );
                        }
                        let position =
                            u32::try_from(index).expect("the block transaction count fits u32");
                        changes.insert(
                            TX_BLOCKS,
                            tx_block_key(entry.tx_hash, block_hash, position),
                            Vec::new(),
                        );
                        tx_list.push(entry);
                    }
                    if let Some(aux_pow) = aux_pow {
                        changes.insert(AUX_POWS, block_hash.as_bytes(), aux_pow.encode());
                    }
                    changes.insert(
                        HEADERS,
                        block_hash.as_bytes(),
                        encode_stored_header(&stored),
                    );
                    changes.insert(BLOCK_TXS, block_hash.as_bytes(), encode_tx_list(&tx_list));
                }
                WriteOp::SetBlockStatus { block_hash, status } => {
                    let stored =
                        self.read_after(&changes, HEADERS, block_hash.as_bytes(), |row| {
                            decoded(HEADERS, row, decode_stored_header)
                        })?;
                    if let Some(stored) = stored {
                        let stored = StoredHeader { status, ..stored };
                        changes.insert(
                            HEADERS,
                            block_hash.as_bytes(),
                            encode_stored_header(&stored),
                        );
                    }
                }
                WriteOp::ConnectHead { head } => {
                    changes.insert(
                        MAIN_CHAIN,
                        height_key(head.height),
                        head.hash.as_bytes().to_vec(),
                    );
                    changes.insert(CHAIN_META, HEAD_KEY, encode_chain_head(&head));
                }
                WriteOp::DisconnectHead { new_head } => {
                    changes.remove(MAIN_CHAIN, height_key(disconnected_height(new_head.height)));
                    changes.insert(CHAIN_META, HEAD_KEY, encode_chain_head(&new_head));
                }
                WriteOp::PutStateRow(row) => {
                    // The value an absent row reads as has no row, and so no bytes to encode.
                    let is_present = !row.is_absent();
                    let (table, key, row) = match row {
                        StateRow::Account(address, record) => (
                            ACCOUNTS,
                            address.as_bytes().to_vec(),
                            is_present.then(|| encode_account(&record)),
                        ),
                        StateRow::AccountPolicyState(address, policy_state) => (
                            ACCOUNT_POLICY_STATES,
                            address.as_bytes().to_vec(),
                            policy_state.as_ref().map(Encode::encode),
                        ),
                        StateRow::Watcher(address, watcher) => (
                            WATCHER_HISTORY,
                            address.as_bytes().to_vec(),
                            is_present.then(|| watcher.encode()),
                        ),
                        StateRow::DelayedTransfer(key, delayed_transfer) => (
                            DELAYED_TRANSFERS,
                            key.to_bytes().to_vec(),
                            delayed_transfer.as_ref().map(Encode::encode),
                        ),
                        StateRow::DelayedSequence(next_sequence_number) => (
                            DELAYED_META,
                            NEXT_SEQUENCE_NUMBER_KEY.into(),
                            is_present.then(|| next_sequence_number.to_be_bytes().to_vec()),
                        ),
                    };
                    changes.set(table, key, row);
                }
                WriteOp::PutBlockUndo { block_hash, undo } => {
                    changes.insert(BLOCK_UNDO, block_hash.as_bytes(), encode_block_undo(&undo));
                }
                WriteOp::DeleteBlockUndo { block_hash } => {
                    changes.remove(BLOCK_UNDO, block_hash.as_bytes());
                }
                WriteOp::PutBlockSignerKeys {
                    block_hash,
                    signer_keys,
                } => {
                    changes.insert(
                        BLOCK_SIGNER_KEYS,
                        block_hash.as_bytes(),
                        encode_block_signer_keys(&signer_keys),
                    );
                }
                WriteOp::DeleteBlockSignerKeys { block_hash } => {
                    changes.remove(BLOCK_SIGNER_KEYS, block_hash.as_bytes());
                }
                WriteOp::PutBlockReleases {
                    block_hash,
                    releases,
                } => {
                    changes.insert(
                        BLOCK_RELEASES,
                        block_hash.as_bytes(),
                        encode_block_releases(&releases),
                    );
                }
                WriteOp::DeleteBlockReleases { block_hash } => {
                    changes.remove(BLOCK_RELEASES, block_hash.as_bytes());
                }
                WriteOp::PutTransferStatus {
                    tx_hash,
                    block_hash,
                    entry,
                } => {
                    changes.insert(
                        TRANSFER_STATUS,
                        transfer_status_key(tx_hash, block_hash),
                        entry.encode(),
                    );
                }
                WriteOp::DeleteTransferStatus {
                    tx_hash,
                    block_hash,
                } => {
                    changes.remove(TRANSFER_STATUS, transfer_status_key(tx_hash, block_hash));
                }
                WriteOp::PutScore { ip, score } => {
                    changes.insert(PEER_SCORES, score_key(ip), vec![score]);
                }
                WriteOp::DeleteScore { ip } => {
                    changes.remove(PEER_SCORES, score_key(ip));
                }
                WriteOp::PutProvenRange { range } => {
                    changes.insert(PROVEN_RANGES, range.after.as_bytes(), range.encode());
                }
                WriteOp::DeleteProvenRange { after } => {
                    changes.remove(PROVEN_RANGES, after.as_bytes());
                }
                WriteOp::PutBlockRecords {
                    block_hash,
                    records,
                } => {
                    changes.insert(
                        BLOCK_RECORDS,
                        block_hash.as_bytes(),
                        encode_block_records(&records),
                    );
                }
                WriteOp::DeleteBlockRecords { block_hash } => {
                    changes.remove(BLOCK_RECORDS, block_hash.as_bytes());
                }
                WriteOp::PutCheckpoint { chain_proof } => {
                    changes.insert(
                        CHECKPOINTS,
                        height_key(chain_proof.last_height),
                        chain_proof.encode(),
                    );
                }
                WriteOp::DeleteCheckpoint { last_height } => {
                    changes.remove(CHECKPOINTS, height_key(last_height));
                }
                WriteOp::PutChainProof { chain_proof } => {
                    changes.insert(CHAIN_META, LATEST_CHAIN_PROOF_KEY, chain_proof.encode());
                }
                WriteOp::DeleteChainProof => {
                    changes.remove(CHAIN_META, LATEST_CHAIN_PROOF_KEY);
                }
                WriteOp::PruneBlock {
                    block_hash,
                    undo,
                    list,
                } => {
                    // A row that is not there is no change: an earlier pass, or a reorg, took it.
                    if undo {
                        changes.remove(BLOCK_UNDO, block_hash.as_bytes());
                    }
                    if list {
                        changes.remove(BLOCK_TXS, block_hash.as_bytes());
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
                        changes.remove(TX_BLOCKS, tx_block_key(tx_hash, block_hash, position));
                    }
                    for entry in entries {
                        changes.remove(TXS, entry.storage_key());
                    }
                    for tx_hash in bodies {
                        changes.remove(TX_BODIES, tx_hash.as_bytes());
                    }
                }
                WriteOp::SetPruneFloors { floors } => {
                    changes.insert(CHAIN_META, PRUNE_FLOORS_KEY, encode_prune_floors(floors));
                }
                WriteOp::SetPruneLeftover { leftover } => {
                    changes.set(
                        CHAIN_META,
                        PRUNE_LEFTOVER_KEY,
                        leftover.as_ref().map(encode_prune_leftover),
                    );
                }
            }
        }
        Ok(changes)
    }

    /// What `read` makes of the row of `key` after `changes`; `None` if there is no such row.
    fn read_after<T>(
        &self,
        changes: &Changes,
        table: &'static str,
        key: &[u8],
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<Option<T>, D::Error> {
        if let Some(changed_row) = changes.0.get(table).and_then(|rows| rows.get(key)) {
            return Ok(changed_row.as_deref().map(read));
        }
        Ok(self.database.row(table, key)?.map(|row| read(&row)))
    }

    fn has_row(
        &self,
        changes: &Changes,
        table: &'static str,
        key: &[u8],
    ) -> Result<bool, D::Error> {
        Ok(self.read_after(changes, table, key, |_| ())?.is_some())
    }

    fn row_bytes(
        &self,
        table: &'static str,
        key: impl AsRef<[u8]>,
    ) -> Option<impl Deref<Target = [u8]>> {
        or_abort(table, self.database.row(table, key.as_ref()))
    }

    /// The row of `key` in a table of encoded rows, decoded.
    fn row<T, E: From<DecodeError> + fmt::Display>(
        &self,
        table: &'static str,
        key: impl AsRef<[u8]>,
        decode: impl FnOnce(&mut Reader<'_>) -> Result<T, E>,
    ) -> Option<T> {
        self.row_bytes(table, key)
            .map(|row| decoded(table, &row, decode))
    }

    /// [`Database::rows`] of a table.
    fn rows(
        &self,
        table: &'static str,
        first_key: &[u8],
        end_key: Option<&[u8]>,
    ) -> impl Iterator<Item = KeyedRow> + use<'_, D> {
        or_abort(table, self.database.rows(table, first_key, end_key))
            .map(move |row| or_abort(table, row))
    }

    /// The rows of `table` whose keys start with `tx_hash`, in the order of the keys.
    fn rows_of(
        &self,
        table: &'static str,
        tx_hash: TxHash,
    ) -> impl Iterator<Item = KeyedRow> + use<'_, D> {
        let end_key = successor(tx_hash.as_bytes());
        self.rows(table, tx_hash.as_bytes(), end_key.as_deref())
    }

    /// The body of a stored entry, which must exist.
    fn required_body(&self, tx_hash: TxHash) -> TxBody {
        self.tx_body(tx_hash).expect("a stored entry has its body")
    }

    /// The `txs` row of an entry of a stored block, which must exist.
    fn required_entry_row(&self, entry: &TxListEntry) -> impl Deref<Target = [u8]> {
        self.row_bytes(TXS, entry.storage_key())
            .expect("every stored block has its listed entries")
    }

    /// The signed copy of `tx_hash` whose `txs` row is `entry_row`; `None` for a proven entry.
    /// The body must exist either way.
    fn signed_copy(&self, tx_hash: TxHash, entry_row: &[u8]) -> Option<Transaction> {
        let body = self.required_body(tx_hash);
        Some(Transaction {
            body,
            authorization: signatures(entry_row)?,
        })
    }
}

impl<D: Database> StateStorage for DiskStorage<D> {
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
        let (key, row) = self
            .rows(DELAYED_TRANSFERS, &from.to_bytes(), None)
            .next()?;
        Some((
            DelayedTransferKey::from_bytes(fixed(DELAYED_TRANSFERS, &key)),
            decoded(DELAYED_TRANSFERS, &row, DelayedTransfer::decode_from),
        ))
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        // The counter with no row is 0, where it starts: that is the rule, and no substitute
        // for a missing value.
        self.row_bytes(DELAYED_META, NEXT_SEQUENCE_NUMBER_KEY)
            .map_or(0, |row| u64::from_be_bytes(fixed(DELAYED_META, &row)))
    }
}

impl<D: Database> Storage for DiskStorage<D> {
    fn write(&mut self, ops: Vec<WriteOp>) {
        let connects_block = ops
            .iter()
            .any(|op| matches!(op, WriteOp::ConnectHead { .. }));
        // A metric: no decision reads it.
        let started = Instant::now();
        or_abort("a write", self.try_write(ops));
        if connects_block {
            self.connect_write_durations.observe(started.elapsed());
        }
    }

    fn tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        let authorization = self.rows_of(TXS, tx_hash).find_map(|(key, row)| {
            // The range holds every key that starts with the hash, whatever its length.
            fixed::<{ 2 * DIGEST_BYTES }>(TXS, &key);
            signatures(&row)
        })?;
        Some(Transaction {
            body: self.required_body(tx_hash),
            authorization,
        })
    }

    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction> {
        self.signed_copy(entry.tx_hash, &self.row_bytes(TXS, entry.storage_key())?)
    }

    fn stored_copy(&self, entry: &TxListEntry) -> Option<Transaction> {
        self.signed_copy(entry.tx_hash, &self.required_entry_row(entry))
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
                    let key = transfer_status_key(tx_hash, block_hash);
                    let entry = self.row(TRANSFER_STATUS, key, TransferStatusEntry::decode_from);
                    matches!(entry, Some(TransferStatusEntry::Requested { .. }))
                }))
            })
            .collect()
    }

    fn has_tx(&self, tx_hash: TxHash) -> bool {
        self.row_bytes(TX_BODIES, tx_hash.as_bytes()).is_some()
    }

    fn has_entry(&self, entry: &TxListEntry) -> bool {
        self.row_bytes(TXS, entry.storage_key()).is_some()
    }

    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash> {
        proven_mark(&self.row_bytes(TXS, entry.storage_key())?)
    }

    fn required_proof(&self, entry: &TxListEntry) -> Option<BlockHash> {
        proven_mark(&self.required_entry_row(entry))
    }

    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.row(HEADERS, block_hash.as_bytes(), decode_stored_header)
    }

    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow> {
        self.row(AUX_POWS, block_hash.as_bytes(), AuxPow::decode_from)
    }

    fn headers(&self) -> Vec<(BlockHash, StoredHeader)> {
        self.rows(HEADERS, &[], None)
            .map(|(block_hash, stored)| {
                (
                    decoded(HEADERS, &block_hash, BlockHash::decode_from),
                    decoded(HEADERS, &stored, decode_stored_header),
                )
            })
            .collect()
    }

    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>> {
        self.row(BLOCK_TXS, block_hash.as_bytes(), decode_tx_list)
    }

    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)> {
        self.rows_of(TX_BLOCKS, tx_hash)
            .map(|(key, _)| {
                // Every key of the range starts with the 32 bytes of the prefix.
                decoded(TX_BLOCKS, &key[32..], |reader| {
                    let block_hash = BlockHash::decode_from(reader)?;
                    let position = u32::from_be_bytes(reader.take_array()?);
                    Ok::<_, DecodeError>((block_hash, position))
                })
            })
            .collect()
    }

    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)> {
        self.rows(MAIN_CHAIN, &[], None)
            .map(|(height, block_hash)| {
                (
                    Height(u64::from_be_bytes(fixed(MAIN_CHAIN, &height))),
                    decoded(MAIN_CHAIN, &block_hash, BlockHash::decode_from),
                )
            })
    }

    fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        self.row(MAIN_CHAIN, height_key(height), BlockHash::decode_from)
    }

    fn head(&self) -> Option<ChainHead> {
        self.row(CHAIN_META, HEAD_KEY, decode_chain_head)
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
        self.rows_of(TRANSFER_STATUS, tx_hash)
            .map(|(key, entry)| {
                // Every key of the range starts with the 32 bytes of the prefix.
                (
                    decoded(TRANSFER_STATUS, &key[32..], BlockHash::decode_from),
                    decoded(TRANSFER_STATUS, &entry, TransferStatusEntry::decode_from),
                )
            })
            .collect()
    }

    fn peer_scores(&self) -> Vec<(IpAddr, u8)> {
        self.rows(PEER_SCORES, &[], None)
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
            height_key(last_height),
            ChainProof::decode_from,
        )
    }

    fn checkpoint_heights(&self) -> Vec<Height> {
        let heights = self.database.keys(CHECKPOINTS, |height| {
            Height(u64::from_be_bytes(fixed(CHECKPOINTS, height)))
        });
        or_abort(CHECKPOINTS, heights)
    }

    fn prune_floors(&self) -> PruneFloors {
        // No row is the start, where a node that never pruned is: that is the rule, and no
        // substitute for a missing value.
        self.row(CHAIN_META, PRUNE_FLOORS_KEY, decode_prune_floors)
            .unwrap_or_default()
    }

    fn prune_leftover(&self) -> Option<PruneLeftover> {
        self.row(CHAIN_META, PRUNE_LEFTOVER_KEY, decode_prune_leftover)
    }

    fn chain_proof(&self) -> Option<ChainProof> {
        self.row(CHAIN_META, LATEST_CHAIN_PROOF_KEY, ChainProof::decode_from)
    }
}

/// The database holds the chain of a network with other parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherNetwork {
    /// The parameters the database was first bound to.
    pub stored: Vec<u8>,
}

fn proven_mark(bytes: &[u8]) -> Option<BlockHash> {
    or_abort(TXS, decode_proven_mark(bytes))
}

fn signatures(bytes: &[u8]) -> Option<RoleLists<Authorization>> {
    proven_mark(bytes)
        .is_none()
        .then(|| or_abort(TXS, decode_exact(bytes)))
}

fn or_abort<T, E: fmt::Display>(doing: &str, result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            error!(target: "storage", %error, "storage failed on {doing}; aborting");
            std::process::abort()
        }
    }
}

/// The `transfer_status` key of the entry of block `block_hash` for the transfer `tx_hash`
/// requested: the transaction's hash, then the block's hash, so that one transfer's entries are one
/// range.
fn transfer_status_key(tx_hash: TxHash, block_hash: BlockHash) -> [u8; TRANSFER_STATUS_KEY_BYTES] {
    let mut key = [0; TRANSFER_STATUS_KEY_BYTES];
    key[..DIGEST_BYTES].copy_from_slice(tx_hash.as_bytes());
    key[DIGEST_BYTES..].copy_from_slice(block_hash.as_bytes());
    key
}

/// A whole key or row, decoded.
fn decoded<T, E: From<DecodeError> + fmt::Display>(
    table: &str,
    bytes: &[u8],
    decode: impl FnOnce(&mut Reader<'_>) -> Result<T, E>,
) -> T {
    let mut reader = Reader::new(bytes);
    let row = decode(&mut reader).and_then(|row| match reader.remaining_len() {
        0 => Ok(row),
        num_bytes => Err(DecodeError::TrailingBytes { num_bytes }.into()),
    });
    or_abort(table, row)
}

/// The `tx_blocks` key of a block that lists a transaction at `position`: the two hashes as in
/// [`transfer_status_key`], then the position.
fn tx_block_key(tx_hash: TxHash, block_hash: BlockHash, position: u32) -> [u8; TX_BLOCK_KEY_BYTES] {
    let mut key = [0; TX_BLOCK_KEY_BYTES];
    key[..TRANSFER_STATUS_KEY_BYTES].copy_from_slice(&transfer_status_key(tx_hash, block_hash));
    key[TRANSFER_STATUS_KEY_BYTES..].copy_from_slice(&position.to_be_bytes());
    key
}

/// The height of the block whose disconnection leaves a head at `new_head_height`.
fn disconnected_height(new_head_height: Height) -> Height {
    let height = new_head_height.0.checked_add(1);
    Height(height.expect("the disconnected block was one above its parent"))
}

const fn height_key(height: Height) -> [u8; 8] {
    height.0.to_be_bytes()
}

/// Key or row bytes of `table`, whose length the table fixes.
fn fixed<const NUM_BYTES: usize>(table: &str, bytes: &[u8]) -> [u8; NUM_BYTES] {
    or_abort(table, bytes.try_into())
}

/// The least key above every key that starts with `hash`; `None` if there is no such key. It ends at
/// the byte it raises: with zeros after that byte, it would be above a shorter key that does not
/// start with `hash`.
fn successor(hash: &[u8; 32]) -> Option<Vec<u8>> {
    let last = hash.iter().rposition(|byte| *byte != u8::MAX)?;
    let mut successor = hash[..=last].to_vec();
    successor[last] = successor[last]
        .checked_add(1)
        .expect("the byte is below u8::MAX");
    Some(successor)
}

#[cfg(test)]
#[path = "disk_storage_test_support.rs"]
pub(crate) mod disk_storage_test_support;

#[cfg(test)]
#[path = "disk_storage_test.rs"]
pub(crate) mod disk_storage_test;
