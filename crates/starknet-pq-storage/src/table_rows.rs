//! The byte encoding of the table rows that are not already a protocol object.

use core::cmp::Ordering;
use core::fmt;
use std::collections::VecDeque;
use std::net::IpAddr;

use starknet_pq_ledger_core::encoding::{
    Decode, DecodeError, Encode, Reader, decode_list, encode_len, encode_list,
};
use starknet_pq_ledger_core::{
    AccountPolicyState, AccountRecord, Amount, CancelCount, DELAYED_TRANSFER_KEY_BYTES,
    DelayedTransfer, DelayedTransferKey, MAX_LOGICAL_KEYS, Nonce, WatcherState, decode_exact,
};
use starknet_pq_p2p::block::BlockHeader;
use starknet_pq_p2p::finality::{FinalityState, FirstLock, LockReason, PendingPin};
use starknet_pq_p2p::hash::{Address, BlockHash};
use starknet_pq_p2p::release_outcome::ReleaseListEntry;
use starknet_pq_p2p::storage::{
    Arrival, ArrivalSource, BlockStatus, BlockUndo, ChainHead, PruneFloors, PruneLeftover,
    StateRow, StoredAuthorization, StoredHeader,
};
use starknet_pq_p2p::tx_list_entry::TxListEntry;
use starknet_pq_p2p::units::Height;
use starknet_pq_pow::work::Work;

const STATUS_STORED: u8 = 0;
const STATUS_STATE_INVALID: u8 = 1;
const STATUS_HEADER_ONLY: u8 = 2;
const ARRIVAL_LIVE: u8 = 0;
const ARRIVAL_SYNCED: u8 = 1;
/// The tag of the `accounts` table in a `block_undo` entry. Tags follow the order of
/// `StateRowKey`'s variants, so that the order of the encoded entries is the key order.
const STATE_TABLE_ACCOUNTS: u8 = 0;
/// The tag of the `account_policy_states` table in a `block_undo` entry.
const STATE_TABLE_ACCOUNT_POLICY_STATES: u8 = 1;
/// The tag of the `delayed_transfers` table in a `block_undo` entry.
const STATE_TABLE_DELAYED_TRANSFERS: u8 = 2;
/// The tag of the `delayed_meta` table in a `block_undo` entry.
const STATE_TABLE_DELAYED_META: u8 = 3;
/// The watcher row follows the delayed sequence in state key order.
const STATE_TABLE_WATCHER_HISTORY: u8 = 4;
/// The mark of a `block_undo` entry whose row did not exist before the block.
const ROW_ABSENT: u8 = 0;
/// The mark of a `block_undo` entry whose row existed before the block; the row follows.
const ROW_PRESENT: u8 = 1;

pub fn encode_stored_header(stored: &StoredHeader) -> Vec<u8> {
    // Taken apart with no `..`: a field added to either struct does not compile until the row
    // holds it.
    let StoredHeader {
        header,
        height,
        total_work,
        status,
        arrival: Arrival { time_secs, source },
        validated_secs,
    } = *stored;
    let mut out = header.encode();
    height.encode_to(&mut out);
    total_work.encode_to(&mut out);
    out.push(encode_status(status));
    time_secs.encode_to(&mut out);
    out.push(match source {
        ArrivalSource::Live => ARRIVAL_LIVE,
        ArrivalSource::Synced => ARRIVAL_SYNCED,
    });
    match validated_secs {
        None => out.push(ROW_ABSENT),
        Some(validated_secs) => {
            out.push(ROW_PRESENT);
            validated_secs.encode_to(&mut out);
        }
    }
    out
}

pub fn decode_stored_header(reader: &mut Reader<'_>) -> Result<StoredHeader, DecodeError> {
    Ok(StoredHeader {
        header: BlockHeader::decode_from(reader)?,
        height: Height::decode_from(reader)?,
        total_work: Work::decode_from(reader)?,
        status: match reader.read_u8()? {
            STATUS_STORED => BlockStatus::Stored,
            STATUS_STATE_INVALID => BlockStatus::StateInvalid,
            STATUS_HEADER_ONLY => BlockStatus::HeaderOnly,
            tag => {
                return Err(DecodeError::UnknownTag {
                    type_name: "BlockStatus",
                    tag,
                });
            }
        },
        arrival: Arrival {
            time_secs: reader.read_u64()?,
            source: match reader.read_u8()? {
                ARRIVAL_LIVE => ArrivalSource::Live,
                ARRIVAL_SYNCED => ArrivalSource::Synced,
                tag => {
                    return Err(DecodeError::UnknownTag {
                        type_name: "ArrivalSource",
                        tag,
                    });
                }
            },
        },
        validated_secs: match reader.read_u8()? {
            ROW_ABSENT => None,
            ROW_PRESENT => Some(reader.read_u64()?),
            tag => {
                return Err(DecodeError::UnknownTag {
                    type_name: "validated time",
                    tag,
                });
            }
        },
    })
}

const fn encode_status(status: BlockStatus) -> u8 {
    match status {
        BlockStatus::Stored => STATUS_STORED,
        BlockStatus::StateInvalid => STATUS_STATE_INVALID,
        BlockStatus::HeaderOnly => STATUS_HEADER_ONLY,
    }
}

pub fn encode_chain_head(head: &ChainHead) -> Vec<u8> {
    let mut out = head.hash.encode();
    head.height.encode_to(&mut out);
    head.total_work.encode_to(&mut out);
    out
}

pub fn decode_chain_head(reader: &mut Reader<'_>) -> Result<ChainHead, DecodeError> {
    Ok(ChainHead {
        hash: BlockHash::decode_from(reader)?,
        height: Height::decode_from(reader)?,
        total_work: Work::decode_from(reader)?,
    })
}

/// The tags of a lock reason in a `finality` row, each followed by the block the reason
/// names, if it names one.
const LOCK_PINNED_IS_NOT_CANDIDATE: u8 = 0;
const LOCK_NO_VALIDATED_CANDIDATE: u8 = 1;
const LOCK_RIVAL_WORK: u8 = 2;
const LOCK_SYNCED_RIVAL_WORK: u8 = 3;

/// The bytes of one pending pin in a `finality` row: two hashes and a time.
const PENDING_PIN_BYTES: usize = 72;

pub fn encode_finality_state(state: &FinalityState) -> Vec<u8> {
    let FinalityState {
        decided,
        last_final,
        first_locked,
        pending_pins,
        halted_start_secs,
    } = state;
    let mut out = decided.encode();
    last_final.encode_to(&mut out);
    match first_locked {
        None => out.push(ROW_ABSENT),
        Some(FirstLock { block, reason }) => {
            out.push(ROW_PRESENT);
            block.encode_to(&mut out);
            match reason {
                LockReason::PinnedIsNotCandidate { candidate } => {
                    out.push(LOCK_PINNED_IS_NOT_CANDIDATE);
                    candidate.encode_to(&mut out);
                }
                LockReason::NoValidatedCandidate => out.push(LOCK_NO_VALIDATED_CANDIDATE),
                LockReason::RivalWork { rival } => {
                    out.push(LOCK_RIVAL_WORK);
                    rival.encode_to(&mut out);
                }
                LockReason::SyncedRivalWork => out.push(LOCK_SYNCED_RIVAL_WORK),
            }
        }
    }
    match halted_start_secs {
        None => out.push(ROW_ABSENT),
        Some(start_secs) => {
            out.push(ROW_PRESENT);
            start_secs.encode_to(&mut out);
        }
    }
    for pin in pending_pins {
        let PendingPin {
            root,
            pinned,
            start_secs,
        } = pin;
        root.encode_to(&mut out);
        pinned.encode_to(&mut out);
        start_secs.encode_to(&mut out);
    }
    out
}

/// Reads a `finality` row to its end: the pending pins are what follows the fixed part.
pub fn decode_finality_state(reader: &mut Reader<'_>) -> Result<FinalityState, DecodeError> {
    let decided = BlockHash::decode_from(reader)?;
    let last_final = BlockHash::decode_from(reader)?;
    let first_locked = match reader.read_u8()? {
        ROW_ABSENT => None,
        ROW_PRESENT => {
            let block = BlockHash::decode_from(reader)?;
            let reason = match reader.read_u8()? {
                LOCK_PINNED_IS_NOT_CANDIDATE => LockReason::PinnedIsNotCandidate {
                    candidate: BlockHash::decode_from(reader)?,
                },
                LOCK_NO_VALIDATED_CANDIDATE => LockReason::NoValidatedCandidate,
                LOCK_RIVAL_WORK => LockReason::RivalWork {
                    rival: BlockHash::decode_from(reader)?,
                },
                LOCK_SYNCED_RIVAL_WORK => LockReason::SyncedRivalWork,
                tag => {
                    return Err(DecodeError::UnknownTag {
                        type_name: "lock reason",
                        tag,
                    });
                }
            };
            Some(FirstLock { block, reason })
        }
        tag => {
            return Err(DecodeError::UnknownTag {
                type_name: "first locked block",
                tag,
            });
        }
    };
    let halted_start_secs = match reader.read_u8()? {
        ROW_ABSENT => None,
        ROW_PRESENT => Some(reader.read_u64()?),
        tag => {
            return Err(DecodeError::UnknownTag {
                type_name: "halted window start",
                tag,
            });
        }
    };
    let mut pending_pins = VecDeque::with_capacity(reader.remaining_len() / PENDING_PIN_BYTES);
    while reader.remaining_len() > 0 {
        pending_pins.push_back(PendingPin {
            root: BlockHash::decode_from(reader)?,
            pinned: BlockHash::decode_from(reader)?,
            start_secs: reader.read_u64()?,
        });
    }
    Ok(FinalityState {
        decided,
        last_final,
        first_locked,
        pending_pins,
        halted_start_secs,
    })
}

/// A signed `txs` entry begins with its sender count. Reserve a byte beyond the
/// largest such count for a proven entry (§8.7).
const PROVEN_MARK: u8 = 0xff;
const _: () = assert!(MAX_LOGICAL_KEYS < PROVEN_MARK as u16);

pub(crate) fn encode_authorization(authorization: &StoredAuthorization) -> Vec<u8> {
    match authorization {
        StoredAuthorization::Signed(signatures) => signatures.encode(),
        StoredAuthorization::Proven(after) => {
            let mut bytes = vec![PROVEN_MARK];
            after.encode_to(&mut bytes);
            bytes
        }
    }
}

/// Read the mark without decoding signatures. A signed row is decoded as a whole
/// by the caller when it needs the signed transaction.
pub(crate) fn decode_proven_mark(bytes: &[u8]) -> Result<Option<BlockHash>, DecodeError> {
    match bytes {
        [PROVEN_MARK, after @ ..] => decode_exact(after).map(Some),
        [count, ..] if u16::from(*count) <= MAX_LOGICAL_KEYS => Ok(None),
        [tag, ..] => Err(DecodeError::UnknownTag {
            type_name: "stored authorization",
            tag: *tag,
        }),
        [] => Err(DecodeError::UnexpectedEnd {
            needed: 1,
            remaining: 0,
        }),
    }
}

/// The `chain_meta` row of the pruning pass's floors: the height below which undo records are
/// gone, the one below which bodies are, then the bodies' floor at the end of the range the
/// pass is in, each as a height encodes.
pub fn encode_prune_floors(floors: PruneFloors) -> Vec<u8> {
    let PruneFloors {
        undo,
        bodies,
        bodies_end,
    } = floors;
    let mut out = undo.encode();
    bodies.encode_to(&mut out);
    bodies_end.encode_to(&mut out);
    out
}

pub fn decode_prune_floors(reader: &mut Reader<'_>) -> Result<PruneFloors, DecodeError> {
    Ok(PruneFloors {
        undo: Height::decode_from(reader)?,
        bodies: Height::decode_from(reader)?,
        bodies_end: Height::decode_from(reader)?,
    })
}

/// The `chain_meta` row of what the pruning pass left of a block: the block's hash, the
/// position of the first entry left as a little-endian `u32`, then a `u32` count and each
/// entry left as a `block_txs` row holds one, in block order.
pub fn encode_prune_leftover(leftover: &PruneLeftover) -> Vec<u8> {
    let PruneLeftover {
        block_hash,
        first_position,
        listed,
    } = leftover;
    let mut out = block_hash.encode();
    out.extend_from_slice(&first_position.to_le_bytes());
    encode_list(listed, &mut out);
    out
}

pub fn decode_prune_leftover(reader: &mut Reader<'_>) -> Result<PruneLeftover, DecodeError> {
    Ok(PruneLeftover {
        block_hash: BlockHash::decode_from(reader)?,
        first_position: reader.read_u32()?,
        // The row was written by this process from a stored block's list: the input bounds
        // the count.
        listed: decode_list(reader, "pruning leftover", usize::MAX)?,
    })
}

/// A `block_txs` row: a `u32` count, then each entry of the block's transaction list, in block
/// order ([`TxListEntry`]).
pub fn encode_tx_list(tx_list: &[TxListEntry]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(4 + tx_list.iter().map(TxListEntry::encoded_len).sum::<usize>());
    encode_list(tx_list, &mut out);
    out
}

pub fn decode_tx_list(reader: &mut Reader<'_>) -> Result<Vec<TxListEntry>, DecodeError> {
    // The row was written by this process from a validated block: the input bounds the count.
    decode_list(reader, "block transaction list", usize::MAX)
}

/// A u32 count followed by the hash and local effect of each transfer examined in order.
/// Each entry takes 33 bytes, or 41 including a rescheduled transfer's new deadline.
pub fn encode_block_releases(releases: &[ReleaseListEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + releases.len() * 41);
    encode_list(releases, &mut out);
    out
}

pub fn decode_block_releases(
    reader: &mut Reader<'_>,
) -> Result<Vec<ReleaseListEntry>, DecodeError> {
    // The row was written by this process for a block it executed: the input bounds the count.
    decode_list(reader, "block releases", usize::MAX)
}

/// Each account stores its balance, nonce, waiting fees and cancel count in 44 bytes. Alerts
/// use the watcher table.
pub fn encode_account(record: &AccountRecord) -> Vec<u8> {
    let AccountRecord {
        balance,
        nonce,
        waiting_fees,
        cancel_count,
    } = record;
    let mut out = balance.encode();
    nonce.encode_to(&mut out);
    waiting_fees.encode_to(&mut out);
    cancel_count.encode_to(&mut out);
    out
}

pub fn decode_account(reader: &mut Reader<'_>) -> Result<AccountRecord, DecodeError> {
    Ok(AccountRecord {
        balance: Amount::decode_from(reader)?,
        nonce: Nonce::decode_from(reader)?,
        waiting_fees: Amount::decode_from(reader)?,
        cancel_count: CancelCount::decode_from(reader)?,
    })
}

/// Why the bytes of a `block_undo` row are not the encoding of an undo record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockUndoDecodeError {
    /// The bytes are not the canonical encoding of the row's fields: they end early, a tag
    /// names no state table or no presence mark, or a value does not decode.
    Encoding(DecodeError),
    /// The key of entry `index`, counted from zero, is below the key of the entry before it.
    OutOfKeyOrder { index: usize },
    /// The key of entry `index`, counted from zero, is the key of the entry before it.
    RepeatedEntry { index: usize },
    /// Entry `index`, counted from zero, is marked as a row that existed, with the value an
    /// absent row reads as.
    AbsentValueMarkedPresent { index: usize },
}

impl fmt::Display for BlockUndoDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encoding(error) => write!(formatter, "{error}"),
            Self::OutOfKeyOrder { index } => {
                write!(formatter, "undo entry {index} is out of key order")
            }
            Self::RepeatedEntry { index } => {
                write!(formatter, "undo entry {index} repeats the key before it")
            }
            Self::AbsentValueMarkedPresent { index } => write!(
                formatter,
                "undo entry {index} is marked present with the value of an absent row"
            ),
        }
    }
}

impl std::error::Error for BlockUndoDecodeError {}

impl From<DecodeError> for BlockUndoDecodeError {
    fn from(error: DecodeError) -> Self {
        Self::Encoding(error)
    }
}

/// A `block_undo` row: a `u32` count of entries, then each entry of
/// [`BlockUndo::rows_before`]: the tag byte of its state table (0 for `accounts`, 1 for
/// `account_policy_states`, 2 for `delayed_transfers`, 3 for `delayed_meta`, 4 for `watcher_history`),
/// its key in that table
/// (an address of 32 bytes, the 16 bytes of a delayed transfer's key, or nothing for the one row of
/// `delayed_meta`), and its earlier value: the byte 0 for a row that was absent, or the byte 1
/// and the length-prefixed row of the table.
pub fn encode_block_undo(undo: &BlockUndo) -> Vec<u8> {
    let mut out = Vec::new();
    encode_len(undo.rows_before.len(), &mut out);
    for row_before in &undo.rows_before {
        let delayed_transfer_key: [u8; DELAYED_TRANSFER_KEY_BYTES];
        // The table's tag, the row's key in it, and the row as the table holds it.
        let (table, key, row) = match row_before {
            StateRow::Account(address, record) => (
                STATE_TABLE_ACCOUNTS,
                address.as_bytes().as_slice(),
                Some(encode_account(record)),
            ),
            StateRow::AccountPolicyState(address, policy_state) => (
                STATE_TABLE_ACCOUNT_POLICY_STATES,
                address.as_bytes().as_slice(),
                policy_state.as_ref().map(AccountPolicyState::encode),
            ),
            StateRow::Watcher(address, watcher) => (
                STATE_TABLE_WATCHER_HISTORY,
                address.as_bytes().as_slice(),
                Some(watcher.encode()),
            ),
            StateRow::DelayedTransfer(key, delayed_transfer) => {
                delayed_transfer_key = key.to_bytes();
                (
                    STATE_TABLE_DELAYED_TRANSFERS,
                    delayed_transfer_key.as_slice(),
                    delayed_transfer.as_ref().map(DelayedTransfer::encode),
                )
            }
            StateRow::DelayedSequence(next_sequence_number) => (
                STATE_TABLE_DELAYED_META,
                [].as_slice(),
                Some(next_sequence_number.encode()),
            ),
        };
        out.push(table);
        out.extend_from_slice(key);
        // A row that was absent is the absent mark, whatever value stands for it.
        let row = row.filter(|_| !row_before.is_absent());
        match row {
            None => out.push(ROW_ABSENT),
            Some(row) => {
                out.push(ROW_PRESENT);
                encode_len(row.len(), &mut out);
                out.extend_from_slice(&row);
            }
        }
    }
    out
}

/// Reads a `block_undo` row. The entries must be in key order with no key twice, and an
/// absent row has one encoding, the absent mark.
///
/// # Errors
///
/// See [`BlockUndoDecodeError`].
pub fn decode_block_undo(reader: &mut Reader<'_>) -> Result<BlockUndo, BlockUndoDecodeError> {
    // The row was written by this process from an applied block: the input bounds the count.
    let num_entries = reader.read_len("undo entries", usize::MAX)?;
    // Every entry takes at least one byte, so the remaining input also bounds the count.
    let mut rows_before: Vec<StateRow> =
        Vec::with_capacity(num_entries.min(reader.remaining_len()));
    for index in 0..num_entries {
        // With each row, whether the entry carried it or the absent mark.
        let (row_before, was_present) = match reader.read_u8()? {
            STATE_TABLE_ACCOUNTS => {
                let address = Address::decode_from(reader)?;
                let record = decode_row_before(reader, "AccountRecord row", decode_account)?;
                let was_present = record.is_some();
                (
                    StateRow::Account(address, record.unwrap_or_default()),
                    was_present,
                )
            }
            STATE_TABLE_ACCOUNT_POLICY_STATES => {
                let address = Address::decode_from(reader)?;
                let policy_state = decode_row_before(
                    reader,
                    "AccountPolicyState row",
                    AccountPolicyState::decode_from,
                )?;
                let was_present = policy_state.is_some();
                (
                    StateRow::AccountPolicyState(address, policy_state),
                    was_present,
                )
            }
            STATE_TABLE_WATCHER_HISTORY => {
                let address = Address::decode_from(reader)?;
                let watcher =
                    decode_row_before(reader, "WatcherState row", WatcherState::decode_from)?;
                let was_present = watcher.is_some();
                (
                    StateRow::Watcher(address, watcher.unwrap_or_default()),
                    was_present,
                )
            }
            STATE_TABLE_DELAYED_TRANSFERS => {
                let key = DelayedTransferKey::from_bytes(reader.take_array()?);
                let delayed_transfer =
                    decode_row_before(reader, "DelayedTransfer row", DelayedTransfer::decode_from)?;
                let was_present = delayed_transfer.is_some();
                (
                    StateRow::DelayedTransfer(key, delayed_transfer),
                    was_present,
                )
            }
            STATE_TABLE_DELAYED_META => {
                let next_sequence_number =
                    decode_row_before(reader, "next sequence number row", |row| row.read_u64())?;
                let was_present = next_sequence_number.is_some();
                // The counter with no row is 0, where it starts: that is the rule, and no
                // substitute for a missing value.
                (
                    StateRow::DelayedSequence(next_sequence_number.unwrap_or(0)),
                    was_present,
                )
            }
            tag => {
                return Err(DecodeError::UnknownTag {
                    type_name: "state table",
                    tag,
                }
                .into());
            }
        };
        // The absent mark is the one encoding of a row that was absent.
        if was_present && row_before.is_absent() {
            return Err(BlockUndoDecodeError::AbsentValueMarkedPresent { index });
        }
        if let Some(previous) = rows_before.last() {
            match row_before.key().cmp(&previous.key()) {
                Ordering::Greater => {}
                Ordering::Equal => return Err(BlockUndoDecodeError::RepeatedEntry { index }),
                Ordering::Less => return Err(BlockUndoDecodeError::OutOfKeyOrder { index }),
            }
        }
        rows_before.push(row_before);
    }
    Ok(BlockUndo { rows_before })
}

/// The earlier value of a `block_undo` entry: `None` for the absent mark, or the row decoded
/// by `decode_row`, which must use every byte of the row's length.
fn decode_row_before<T>(
    reader: &mut Reader<'_>,
    row_name: &'static str,
    decode_row: impl FnOnce(&mut Reader<'_>) -> Result<T, DecodeError>,
) -> Result<Option<T>, DecodeError> {
    match reader.read_u8()? {
        ROW_ABSENT => Ok(None),
        ROW_PRESENT => {
            let row_len = reader.read_len(row_name, usize::MAX)?;
            let mut row = Reader::new(reader.take(row_len)?);
            let value = decode_row(&mut row)?;
            match row.remaining_len() {
                0 => Ok(Some(value)),
                num_bytes => Err(DecodeError::TrailingBytes { num_bytes }),
            }
        }
        tag => Err(DecodeError::UnknownTag {
            type_name: "undo entry presence",
            tag,
        }),
    }
}

/// The key of a `peer_scores` row: the address as text, which keeps IPv4 and IPv6 apart.
pub fn score_key(ip: IpAddr) -> String {
    ip.to_string()
}

#[cfg(test)]
#[path = "table_rows_test.rs"]
mod table_rows_test;
