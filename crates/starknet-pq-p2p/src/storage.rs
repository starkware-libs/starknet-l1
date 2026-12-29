//! The node's tables (design §5.1) behind a general trait, with an in-memory implementation.
//!
//! [`StateStorage`] exposes accounts, policies, watcher history and the delayed
//! transfer queue to the executor. [`Storage`] adds the other node tables.
//!
//! The node recovers its chain and execution state from these tables. The transaction pool
//! and pending blocks start empty (design §5.3 E9). A single atomic [`Storage::write`] commits
//! each head change with its state updates. Reads are infallible. A storage failure requires
//! the node to abort.
//!
//! [`MemoryStorage`] is the implementation here, for tests and for runs that keep nothing; the
//! disk implementation is the `starknet-pq-storage` crate.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;

pub use starknet_pq_ledger_core::{
    AccountPolicyState, AccountRecord, DelayedTransfer, DelayedTransferKey, WatcherState,
};
use starknet_pq_ledger_core::{Action, Authorization, DIGEST_BYTES, RoleLists};

use crate::block::BlockHeader;
use crate::chain_proof::ChainProof;
use crate::finality::FinalityState;
use crate::hash::{Address, BlockHash, TxHash};
use crate::proven_range::ProvenRange;
use crate::release_outcome::ReleaseListEntry;
use crate::transaction::{Transaction, TxBody};
use crate::transfer_status::{TransferEffect, TransferStatusEntry};
use crate::tx_list_entry::TxListEntry;
use crate::units::Height;
use starknet_pq_pow::aux_pow::AuxPow;
use starknet_pq_pow::work::Work;

/// What is known about a stored block's validity (design §5.1, `headers.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockStatus {
    /// Its header passed the checks of a header (target, proof of work, height, timestamp).
    /// Its transaction list and transactions are not held: they are fetched only for the chain
    /// the node builds on (design §3.5).
    HeaderOnly,
    /// Passed stateless validation. Its state is checked only when it joins the current chain.
    Stored,
    /// Failed state validation, or descends from a block that did. Permanent.
    StateInvalid,
}

/// The body at one position and its effect at inclusion. Effects are available
/// only for transfers on the current chain when decoded bodies were requested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockBody {
    /// Signed fields fetched from local storage.
    pub body: TxBody,
    /// Original transfer outcome, independent of later release or rescheduling.
    pub effect: Option<TransferEffect>,
}

impl BlockBody {
    /// Read the inclusion row only for a known transfer on the current chain.
    pub fn new(
        body: TxBody,
        canonical: Option<BlockHash>,
        requested: impl FnOnce(BlockHash) -> bool,
    ) -> Self {
        let effect = canonical
            .filter(|_| matches!(body.action, Action::Transfer { .. }))
            .map(|hash| {
                if requested(hash) {
                    TransferEffect::Delayed
                } else {
                    TransferEffect::Paid
                }
            });
        Self { body, effect }
    }
}

/// A block that passed stateless validation, as stored: table `headers` (design §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredHeader {
    pub header: BlockHeader,
    pub height: Height,
    /// Work of the chain ending at this block, genesis included.
    pub total_work: Work,
    pub status: BlockStatus,
    pub arrival: Arrival,
    /// When this node held the block's transactions and the block passed stateless
    /// validation, in seconds since the Unix epoch on its clock, and never before the header
    /// arrived. `None` for a header whose block never did: one held alone, or marked invalid
    /// before its transactions came.
    pub validated_secs: Option<u64>,
}

/// When and how this node came to hold a header (design §5.1). It is set when the header is
/// stored, and the block's transactions arriving later do not change it. A start of a node
/// with finality windows makes the source of a header above the last final block synced
/// ([`WriteOp::SetArrivalSynced`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrival {
    /// The block's time on this node's clock, in seconds since the Unix epoch: when the header
    /// was stored, and never before its parent's time.
    pub time_secs: u64,
    pub source: ArrivalSource,
}

impl Arrival {
    /// The arrival of genesis, which a node holds from its configuration.
    pub const GENESIS: Self = Self {
        time_secs: 0,
        source: ArrivalSource::Synced,
    };

    /// When a block whose header arrived so is validated at `now`: never before the arrival,
    /// since the clock a node is given can step back.
    pub fn validated_secs(self, now: u64) -> u64 {
        now.max(self.time_secs)
    }

    /// The arrival of a header stored at `now` from `source`, whose parent arrived as
    /// `parent` says. The parent's time is the least: the clock a node is given can step back.
    pub fn after(parent: Self, source: ArrivalSource, now: u64) -> Self {
        Self {
            time_secs: now.max(parent.time_secs),
            source,
        }
    }
}

/// How a header reached this node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrivalSource {
    /// Announced by a peer unasked, or mined here, with its parent already held.
    Live,
    /// In reply to a request of this node's: a header sync, the filling of a gap, or an
    /// interval synced from proofs. Genesis, which a node holds from its configuration,
    /// counts as synced, and so does a header above the last final block that a node with
    /// finality windows held when it started: what competed with it meanwhile, the node did
    /// not hear.
    Synced,
}

/// The current chain's head: table `chain_meta` (design §5.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainHead {
    pub hash: BlockHash,
    pub height: Height,
    pub total_work: Work,
}

impl ChainHead {
    /// The height of the head's child.
    ///
    /// # Panics
    ///
    /// The head is at height `u64::MAX`, which no chain reaches.
    pub fn next_height(&self) -> Height {
        let next_height = self.height.0.checked_add(1).map(Height);
        next_height.expect("a head's height is at most its timestamp, which is under `u64::MAX`")
    }
}

/// One row of the execution state, key and value together, so that a write can never pair
/// the key of one table with a value of another (design §4.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateRow {
    /// The account's balance, nonce, waiting fees and cancel count. An all-zero record has no
    /// row.
    Account(Address, AccountRecord),
    /// Full policy and pending change. Initial accounts have no row.
    AccountPolicyState(Address, Option<AccountPolicyState>),
    /// `delayed_transfers[key] = delayed_transfer`: a transfer that waits in the queue of
    /// delayed transfers, under its release time and its sequence number
    /// (`docs/agents/ACCOUNT_TX_DESIGN.md`, 2.1). `None` is the absent row.
    DelayedTransfer(DelayedTransferKey, Option<DelayedTransfer>),
    /// `delayed_meta.next_sequence_number = number`: the sequence number that the next
    /// transfer put in the queue takes. 0 is the absent row: the counter starts there.
    DelayedSequence(u64),
    /// The current alert and retained raises of one watcher. The default is an absent row.
    Watcher(Address, WatcherState),
}

impl StateRow {
    /// The row's table and its key in it.
    pub const fn key(&self) -> StateRowKey {
        match self {
            Self::Account(address, _) => StateRowKey::Account(*address),
            Self::AccountPolicyState(address, _) => StateRowKey::AccountPolicyState(*address),
            Self::DelayedTransfer(key, _) => StateRowKey::DelayedTransfer(*key),
            Self::DelayedSequence(_) => StateRowKey::DelayedSequence,
            Self::Watcher(address, _) => StateRowKey::Watcher(*address),
        }
    }

    /// Whether the value is the one an absent row reads as: writing this row deletes it.
    pub fn is_absent(&self) -> bool {
        match self {
            Self::Account(_, record) => *record == AccountRecord::default(),
            Self::AccountPolicyState(_, policy_state) => policy_state.is_none(),
            Self::DelayedTransfer(_, delayed_transfer) => delayed_transfer.is_none(),
            Self::DelayedSequence(next_sequence_number) => *next_sequence_number == 0,
            Self::Watcher(_, watcher) => watcher.history().increases().is_empty(),
        }
    }
}

/// The table of a state row and the row's key in it. Key order, which the entries of a
/// [`BlockUndo`] are in, is the order of this type: by table in the order of the variants,
/// then by the key within the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StateRowKey {
    /// The row of `accounts` at this address.
    Account(Address),
    /// The row of `account_policy_states` at this address.
    AccountPolicyState(Address),
    /// The row of `delayed_transfers` under this key. The rows of the table are in the order
    /// of their keys: by release time, then by sequence number.
    DelayedTransfer(DelayedTransferKey),
    /// The one row of `delayed_meta`: the next sequence number.
    DelayedSequence,
    /// The watcher history row keyed by the watcher's own address.
    Watcher(Address),
}

/// What a block of the current chain did to the execution state, kept so that the block can
/// be undone: table `block_undo` (design §4.2, §5.1). Reverting the block writes every row
/// back as it was, which deletes the rows the block created.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BlockUndo {
    /// The state rows the block wrote, each as it was before the block, in key order
    /// ([`StateRowKey`]): one entry per row, however many times the block wrote it. A row
    /// that was absent before the block has the absent value ([`StateRow::is_absent`]).
    pub rows_before: Vec<StateRow>,
}

/// One entry of `txs`, keyed by the transaction hash and signer keys hash (§5.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredAuthorization {
    Signed(RoleLists<Authorization>),
    /// The block the covering range starts after (§8.7).
    Proven(BlockHash),
}

impl StoredAuthorization {
    /// Split a verified transaction, deriving the entry from the signatures being stored.
    pub fn from_transaction(
        tx_hash: TxHash,
        transaction: Transaction,
    ) -> (TxListEntry, TxBody, Self) {
        let Transaction {
            body,
            authorization,
        } = transaction;
        let entry = TxListEntry {
            tx_hash,
            keys: authorization.signers(),
        };
        (entry, body, Self::Signed(authorization))
    }
}

/// One position of a block being stored. Its body and exact entry are supplied
/// together or must already exist. Existing entries are shared across blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockTx {
    Stored(TxListEntry),
    Signed {
        tx_hash: TxHash,
        transaction: Transaction,
    },
    Proven {
        entry: TxListEntry,
        body: TxBody,
        after: BlockHash,
    },
}

impl BlockTx {
    /// The list entry and, unless already stored, the rows to insert with it.
    pub fn into_parts(self) -> (TxListEntry, Option<(TxBody, StoredAuthorization)>) {
        match self {
            Self::Stored(entry) => (entry, None),
            Self::Signed {
                tx_hash,
                transaction,
            } => {
                let (entry, body, authorization) =
                    StoredAuthorization::from_transaction(tx_hash, transaction);
                (entry, Some((body, authorization)))
            }
            Self::Proven { entry, body, after } => {
                (entry, Some((body, StoredAuthorization::Proven(after))))
            }
        }
    }
}

/// One write to the tables. A [`Storage::write`] applies its operations in order, atomically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteOp {
    /// Store verified signatures for these keys, replacing a proof mark but keeping
    /// the first signed copy (§8.7).
    PutTx {
        tx_hash: TxHash,
        transaction: Transaction,
    },
    /// Replace only the listed signatures with the start of their proven range (§8.7).
    MarkProven {
        entry: TxListEntry,
        after: BlockHash,
    },
    /// Store the header, proof of work, transaction list, bodies, authorizations and
    /// reverse index together (§5.3 E3).
    PutBlock {
        block_hash: BlockHash,
        stored: StoredHeader,
        /// The block's proof of work. Only genesis has none.
        aux_pow: Option<Box<AuxPow>>,
        transactions: Vec<BlockTx>,
    },
    /// Store a header and its proof of work without the block's transactions, with the status
    /// `stored` has: [`BlockStatus::HeaderOnly`], or [`BlockStatus::StateInvalid`] under an
    /// invalid parent. [`Self::PutBlock`] replaces the header once the transactions are held.
    PutHeader {
        block_hash: BlockHash,
        stored: StoredHeader,
        aux_pow: Box<AuxPow>,
    },
    /// `headers[block_hash].arrival.source = synced`, for a header above the last final block
    /// that a node with finality windows held when it started (design §4.10).
    SetArrivalSynced { block_hash: BlockHash },
    /// `headers[block_hash].status = status` (design §5.3 E8).
    SetBlockStatus {
        block_hash: BlockHash,
        status: BlockStatus,
    },
    /// The head advances by one block: `main_chain[head.height] = head.hash` and `chain_meta.head =
    /// head`, as one op so the two can never be written apart (design §5.3 E4).
    ConnectHead { head: ChainHead },
    /// The head retreats by one block: `main_chain[new_head.height + 1]` is deleted and
    /// `chain_meta.head = new_head` (design §5.3 E5).
    DisconnectHead { new_head: ChainHead },
    /// Writes the state row, or deletes it when its value is the absent one
    /// ([`StateRow::is_absent`]).
    PutStateRow(StateRow),
    /// `block_undo[block_hash] = undo`, in the write that connects the block (design §5.3 E4).
    PutBlockUndo {
        block_hash: BlockHash,
        undo: BlockUndo,
    },
    /// Deletes `block_undo[block_hash]`, in the write that disconnects the block (design §5.3
    /// E5).
    DeleteBlockUndo { block_hash: BlockHash },
    /// `block_releases[block_hash] = releases`, in the write that connects the block: each
    /// delayed transfer its release phase examined, in order, with its hash and local effect
    /// (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.4). A local table, not state.
    PutBlockReleases {
        block_hash: BlockHash,
        releases: Vec<ReleaseListEntry>,
    },
    /// Deletes `block_releases[block_hash]`, in the write that disconnects the block.
    DeleteBlockReleases { block_hash: BlockHash },
    /// `transfer_status[(tx_hash, block_hash)] = entry`, in the write that connects the block:
    /// what it did with the delayed transfer `tx_hash` requested, its request or its release
    /// phase's outcome (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.4). A local table, not state.
    PutTransferStatus {
        tx_hash: TxHash,
        block_hash: BlockHash,
        entry: TransferStatusEntry,
    },
    /// Deletes `transfer_status[(tx_hash, block_hash)]`, if it is there, in the write that
    /// disconnects the block.
    DeleteTransferStatus {
        tx_hash: TxHash,
        block_hash: BlockHash,
    },
    /// `chain_meta.finality = state`: what the finality windows decided (design §4.10).
    PutFinalityState(FinalityState),
    /// `peer_scores[ip] = score`: the bad points of an address.
    PutScore { ip: IpAddr, score: u8 },
    /// Deletes `peer_scores[ip]`, if it is there: the score reached zero.
    DeleteScore { ip: IpAddr },
    /// `proven_ranges[range.after] = range` (design §8.4): a range of the proven chain, keyed
    /// by the block before it.
    PutProvenRange { range: ProvenRange },
    /// Deletes `proven_ranges[after]`.
    DeleteProvenRange { after: BlockHash },
    /// Stores the node's chain proof, in place of the one before (design §8.4).
    PutChainProof { chain_proof: ChainProof },
    /// Deletes the node's chain proof, if it holds one.
    DeleteChainProof,
    /// Deletes what a node no longer keeps of a block that is past a cut-off of its retention,
    /// on the current chain or off it. A row that is not there is skipped. Where the pruning pass
    /// got is in the same write, so a pass that a crash stops goes on from there.
    PruneBlock {
        block_hash: BlockHash,
        /// Whether `block_undo[block_hash]` goes.
        undo: bool,
        /// Whether `block_txs[block_hash]`, the block's list of transactions, goes. The
        /// transactions go by [`WriteOp::PruneTxs`], in this write or in later ones.
        list: bool,
    },
    /// Deletes some transactions of a block whose list of transactions went: a piece of the
    /// block. A row that is not there is skipped.
    PruneTxs {
        block_hash: BlockHash,
        /// The position in the block's list of the first of `listed`.
        first_position: u32,
        /// Entries of the block's list, in block order from `first_position`: the entry of
        /// `tx_blocks` that says each is in this block at its position goes.
        listed: Vec<TxHash>,
        /// The entries whose row of `txs` goes, the signatures or the mark of a proof: those
        /// of this piece that no other stored block lists with the same keys.
        entries: Vec<TxListEntry>,
        /// The transactions whose body goes: those of `listed` that no other stored block
        /// lists, with any keys.
        bodies: Vec<TxHash>,
    },
    /// Stores the heights below which the pruning pass has been over the current chain.
    SetPruneFloors { floors: PruneFloors },
    /// Stores what the pruning pass left of the last block it took the list of, in place of
    /// what it left before; `None` when it left nothing.
    SetPruneLeftover { leftover: Option<PruneLeftover> },
}

/// How far the pruning pass got: every block of the current chain below a height, but genesis,
/// was pruned of that kind of data. All start at height 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruneFloors {
    /// Undo records are gone below this height. Blocks off the current chain below it may go
    /// whole, but for their headers.
    pub undo: Height,
    /// Transaction lists are gone below this height, and so are the transactions' rows, but
    /// those of [`PruneLeftover`] and those another stored block still lists
    /// ([`WriteOp::PruneTxs`]).
    pub bodies: Height,
    /// The bodies' floor once the pass is through with the range of the proven chain it is in:
    /// one above the range's last block, and `bodies` between two ranges. The bodies of a range
    /// go whole (design §8.4), so a block below this height is reverted no more, though the
    /// pass may not have been over it yet.
    pub bodies_end: Height,
}

impl PruneFloors {
    /// The last block of the last range of the proven chain whose bodies the pass began to
    /// delete; genesis for none.
    pub(crate) fn last_of_pruned_ranges(self) -> Height {
        self.bodies_end
            .minus(1)
            .expect("the floors start at height 1")
    }
}

impl Default for PruneFloors {
    fn default() -> Self {
        Self {
            undo: Height(1),
            bodies: Height(1),
            bodies_end: Height(1),
        }
    }
}

/// What the pruning pass left of a block it deleted in part: the block's list of transactions
/// is gone, and these entries of it are still to go, with the transactions' rows. The block
/// is on the current chain below the bodies' floor, or off it below the undo records' floor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneLeftover {
    pub block_hash: BlockHash,
    /// The position in the block's list of the first of `listed`.
    pub first_position: u32,
    /// The entries of the block's list from `first_position` to its end, in block order, with
    /// their keys: the list that named the rows of `txs` is gone.
    pub listed: Vec<TxListEntry>,
}

/// The reads of the execution state: what the rules read when a block is applied. The
/// executor is given this trait and no other, so it cannot read node storage.
pub trait StateStorage {
    /// The account's record after the head; the empty record for an address with no row.
    fn account(&self, address: Address) -> AccountRecord;

    /// The stored policy with its scheme-tagged public keys and any pending policy change.
    /// An account without a row uses the initial policy.
    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState>;

    /// A watcher that has never raised an alert reads as the empty state.
    fn watcher(&self, address: Address) -> WatcherState;

    /// The first row of the queue of delayed transfers at or after `from`, with its key: the
    /// row of the least key that is not below `from`. `None` when the queue holds no row
    /// there. The head of the queue is the first row at or after the least key, release time
    /// 0 and sequence number 0.
    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)>;

    /// The sequence number that the next transfer put in the queue takes; 0 before any was.
    fn next_delayed_sequence_number(&self) -> u64;
}

/// The node's tables (design §5.1): the execution state, and node storage, which holds what
/// arrived from the network and what the node decided about it.
pub trait Storage: StateStorage {
    /// Applies `ops` in order as one atomic write. A storage on disk has it there when the call
    /// returns, so a crash takes back no call that returned.
    fn write(&mut self, ops: Vec<WriteOp>);

    /// Any signed copy of this body, or `None` if none has signatures.
    fn tx(&self, tx_hash: TxHash) -> Option<Transaction>;

    /// Only the copy signed by the keys of `entry`. Absent and proven entries return `None`.
    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction>;

    /// The transaction's body, with or without its authorization; `None` for no row.
    fn tx_body(&self, tx_hash: TxHash) -> Option<TxBody>;

    /// [`Self::tx_body`] of each of `tx_hashes`, in their order.
    fn tx_bodies(&self, tx_hashes: &[TxHash]) -> Vec<Option<TxBody>> {
        tx_hashes
            .iter()
            .map(|tx_hash| self.tx_body(*tx_hash))
            .collect()
    }

    /// Read a block's body slots in order. Pass the canonical inclusion hash only
    /// when transfer effects are requested.
    fn block_bodies(
        &self,
        tx_hashes: &[TxHash],
        canonical: Option<BlockHash>,
    ) -> Vec<Option<BlockBody>> {
        tx_hashes
            .iter()
            .map(|&tx_hash| {
                let body = self.tx_body(tx_hash)?;
                Some(BlockBody::new(body, canonical, |hash| {
                    self.transfer_status(tx_hash)
                        .into_iter()
                        .any(|(block, entry)| {
                            block == hash && matches!(entry, TransferStatusEntry::Requested { .. })
                        })
                }))
            })
            .collect()
    }

    /// Whether any stored copy has this transaction hash.
    fn has_tx(&self, tx_hash: TxHash) -> bool;

    /// Whether the listed copy is stored, signed or proven.
    fn has_entry(&self, entry: &TxListEntry) -> bool;

    /// The range start for this entry, or `None` if signed or absent (§8.7).
    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash>;

    /// As [`Self::proven_by`] for an entry of a stored block, where only a signed
    /// entry can return `None`.
    fn required_proof(&self, entry: &TxListEntry) -> Option<BlockHash> {
        assert!(
            self.has_entry(entry),
            "every stored block has its listed entries"
        );
        self.proven_by(entry)
    }

    /// The bodies of signed or proven entries, in order. A new block may list
    /// keys the node does not hold yet, even for a body it already has.
    fn listed_bodies(&self, entries: &[&TxListEntry]) -> Vec<Option<TxBody>> {
        entries
            .iter()
            .map(|entry| {
                self.has_entry(entry).then(|| {
                    self.tx_body(entry.tx_hash)
                        .expect("every stored entry has its body")
                })
            })
            .collect()
    }

    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader>;

    /// The AuxPoW a block or a header was written with; `None` for genesis and for a block the
    /// storage has no header of.
    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow>;

    /// Every stored block and header, current chain and side chains, in no particular order.
    fn headers(&self) -> Vec<(BlockHash, StoredHeader)>;

    /// The ordered transaction list of a stored block, each hash with the public keys of the
    /// block's copy.
    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>>;

    /// The exact signed copy of a stored block's entry. Only a proven entry has none.
    fn stored_copy(&self, entry: &TxListEntry) -> Option<Transaction> {
        let copy = self.listed_tx(entry);
        if copy.is_none() {
            assert!(
                self.proven_by(entry).is_some(),
                "every stored block has its listed entries"
            );
            assert!(
                self.has_tx(entry.tx_hash),
                "every stored entry has its body"
            );
        }
        copy
    }

    /// The signed copies in block order. `None` for an unknown block or a block
    /// with at least one proven entry (§8.7).
    fn block_copies(&self, block_hash: BlockHash) -> Option<Vec<Transaction>> {
        self.block_txs(block_hash)?
            .iter()
            .map(|entry| self.stored_copy(entry))
            .collect()
    }

    /// Each stored block containing `tx_hash` and its zero-based position there, across forks.
    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)>;

    /// Every entry of the current chain in ascending height order, including genesis.
    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)>;

    fn main_chain_at(&self, height: Height) -> Option<BlockHash>;

    /// `None` before the first start wrote genesis.
    fn head(&self) -> Option<ChainHead>;

    /// The undo record of a block of the current chain; `None` for any other block.
    fn block_undo(&self, block_hash: BlockHash) -> Option<BlockUndo>;

    /// Each delayed transfer the release phase of a block of the current chain above genesis
    /// examined, in order, including reschedules. The hash identifies the status row
    /// to delete on disconnect. Returns `None` for genesis and other branches.
    fn block_releases(&self, block_hash: BlockHash) -> Option<Vec<ReleaseListEntry>>;

    /// What each block of the current chain did with the delayed transfer `tx_hash` requested,
    /// with the block's hash, in the order of the hashes, not of the chain
    /// (`docs/agents/ACCOUNT_TX_DESIGN.md`, 4.4): empty for a transaction that requested no
    /// transfer that waits, or one no block of the chain included.
    fn transfer_status(&self, tx_hash: TxHash) -> Vec<(BlockHash, TransferStatusEntry)>;

    fn peer_scores(&self) -> Vec<(IpAddr, u8)>;

    /// What the finality windows decided (design §4.10); `None` on a node that has run none.
    fn finality_state(&self) -> Option<FinalityState>;

    /// The range of the proven chain that starts after the block `after` (design §8.4).
    fn proven_range(&self, after: BlockHash) -> Option<ProvenRange>;

    /// The node's chain proof, if it holds one (design §8.4).
    fn chain_proof(&self) -> Option<ChainProof>;

    /// How far the pruning pass got; the start for a node that never pruned.
    fn prune_floors(&self) -> PruneFloors;

    /// What the pruning pass left of the last block it took the list of; `None` when it left
    /// nothing.
    fn prune_leftover(&self) -> Option<PruneLeftover>;
}

/// The tables in process memory. Lost on exit. Two are equal when every table holds the same
/// rows.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MemoryStorage {
    tx_bodies: HashMap<TxHash, TxBody>,
    txs: BTreeMap<[u8; 2 * DIGEST_BYTES], StoredAuthorization>,
    proven_ranges: HashMap<BlockHash, ProvenRange>,
    chain_proof: Option<ChainProof>,
    headers: HashMap<BlockHash, StoredHeader>,
    aux_pows: HashMap<BlockHash, AuxPow>,
    block_txs: HashMap<BlockHash, Vec<TxListEntry>>,
    tx_blocks: HashMap<TxHash, HashSet<(BlockHash, u32)>>,
    main_chain: BTreeMap<Height, BlockHash>,
    head: Option<ChainHead>,
    accounts: HashMap<Address, AccountRecord>,
    account_policy_states: HashMap<Address, AccountPolicyState>,
    watchers: HashMap<Address, WatcherState>,
    /// The queue of delayed transfers, in the order of its keys.
    delayed_transfers: BTreeMap<DelayedTransferKey, DelayedTransfer>,
    next_delayed_sequence_number: u64,
    block_undo: HashMap<BlockHash, BlockUndo>,
    block_releases: HashMap<BlockHash, Vec<ReleaseListEntry>>,
    transfer_status: BTreeMap<(TxHash, BlockHash), TransferStatusEntry>,
    peer_scores: HashMap<IpAddr, u8>,
    prune_floors: PruneFloors,
    prune_leftover: Option<PruneLeftover>,
    finality_state: Option<FinalityState>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of distinct transaction bodies.
    pub fn num_txs(&self) -> usize {
        self.tx_bodies.len()
    }

    #[cfg(test)]
    pub(crate) fn tx_hashes(&self) -> Vec<TxHash> {
        self.tx_bodies.keys().copied().collect()
    }

    /// Number of rows in `accounts`.
    pub fn num_accounts(&self) -> usize {
        self.accounts.len()
    }

    /// Every row of the execution state, in key order.
    pub fn state_rows(&self) -> Vec<StateRow> {
        let mut rows: Vec<StateRow> = self
            .accounts
            .iter()
            .map(|(address, record)| StateRow::Account(*address, record.clone()))
            .chain(
                self.account_policy_states
                    .iter()
                    .map(|(address, policy_state)| {
                        StateRow::AccountPolicyState(*address, Some(policy_state.clone()))
                    }),
            )
            .chain(
                self.watchers
                    .iter()
                    .map(|(address, watcher)| StateRow::Watcher(*address, watcher.clone())),
            )
            .chain(
                self.delayed_transfers
                    .iter()
                    .map(|(key, delayed_transfer)| {
                        StateRow::DelayedTransfer(*key, Some(delayed_transfer.clone()))
                    }),
            )
            .chain(
                (self.next_delayed_sequence_number != 0)
                    .then_some(StateRow::DelayedSequence(self.next_delayed_sequence_number)),
            )
            .collect();
        rows.sort_by_key(StateRow::key);
        rows
    }

    /// Number of rows in `block_undo`.
    pub fn num_block_undos(&self) -> usize {
        self.block_undo.len()
    }

    fn signed_copy(&self, tx_hash: TxHash, entry: &StoredAuthorization) -> Option<Transaction> {
        let StoredAuthorization::Signed(authorization) = entry else {
            return None;
        };
        Some(Transaction {
            body: self
                .tx_body(tx_hash)
                .expect("every stored entry has its body"),
            authorization: authorization.clone(),
        })
    }
}

impl StateStorage for MemoryStorage {
    fn account(&self, address: Address) -> AccountRecord {
        self.accounts.get(&address).cloned().unwrap_or_default()
    }

    fn account_policy_state(&self, address: Address) -> Option<AccountPolicyState> {
        self.account_policy_states.get(&address).cloned()
    }

    fn watcher(&self, address: Address) -> WatcherState {
        self.watchers.get(&address).cloned().unwrap_or_default()
    }

    fn first_delayed_transfer(
        &self,
        from: DelayedTransferKey,
    ) -> Option<(DelayedTransferKey, DelayedTransfer)> {
        self.delayed_transfers
            .range(from..)
            .next()
            .map(|(key, delayed_transfer)| (*key, delayed_transfer.clone()))
    }

    fn next_delayed_sequence_number(&self) -> u64 {
        self.next_delayed_sequence_number
    }
}

impl Storage for MemoryStorage {
    fn write(&mut self, ops: Vec<WriteOp>) {
        for op in ops {
            match op {
                WriteOp::PutTx {
                    tx_hash,
                    transaction,
                } => {
                    let (entry, body, authorization) =
                        StoredAuthorization::from_transaction(tx_hash, transaction);
                    self.tx_bodies.entry(tx_hash).or_insert(body);
                    let key = entry.storage_key();
                    if !matches!(self.txs.get(&key), Some(StoredAuthorization::Signed(_))) {
                        self.txs.insert(key, authorization);
                    }
                }
                WriteOp::MarkProven { entry, after } => {
                    let slot = self
                        .txs
                        .get_mut(&entry.storage_key())
                        .expect("every covered entry is stored with its block");
                    if matches!(slot, StoredAuthorization::Signed(_)) {
                        *slot = StoredAuthorization::Proven(after);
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
                        let (entry, rows) = transaction.into_parts();
                        if let Some((body, authorization)) = rows {
                            self.tx_bodies.entry(entry.tx_hash).or_insert(body);
                            self.txs.entry(entry.storage_key()).or_insert(authorization);
                        } else {
                            assert!(
                                self.has_tx(entry.tx_hash) && self.has_entry(&entry),
                                "a block must supply each body and entry it does not reuse"
                            );
                        }
                        let position =
                            u32::try_from(index).expect("the block transaction count fits u32");
                        self.tx_blocks
                            .entry(entry.tx_hash)
                            .or_default()
                            .insert((block_hash, position));
                        tx_list.push(entry);
                    }
                    self.headers.insert(block_hash, stored);
                    if let Some(aux_pow) = aux_pow {
                        self.aux_pows.insert(block_hash, *aux_pow);
                    }
                    self.block_txs.insert(block_hash, tx_list);
                }
                WriteOp::PutHeader {
                    block_hash,
                    stored,
                    aux_pow,
                } => {
                    self.headers.insert(block_hash, stored);
                    self.aux_pows.insert(block_hash, *aux_pow);
                }
                WriteOp::SetArrivalSynced { block_hash } => {
                    if let Some(stored) = self.headers.get_mut(&block_hash) {
                        stored.arrival.source = ArrivalSource::Synced;
                    }
                }
                WriteOp::SetBlockStatus { block_hash, status } => {
                    if let Some(stored) = self.headers.get_mut(&block_hash) {
                        stored.status = status;
                    }
                }
                WriteOp::ConnectHead { head } => {
                    self.main_chain.insert(head.height, head.hash);
                    self.head = Some(head);
                }
                WriteOp::DisconnectHead { new_head } => {
                    self.main_chain.remove(&(new_head.height + 1));
                    self.head = Some(new_head);
                }
                WriteOp::PutStateRow(row) => {
                    let absent = row.is_absent();
                    match row {
                        StateRow::Account(address, _) if absent => {
                            self.accounts.remove(&address);
                        }
                        StateRow::Account(address, record) => {
                            self.accounts.insert(address, record);
                        }
                        StateRow::AccountPolicyState(address, None) => {
                            self.account_policy_states.remove(&address);
                        }
                        StateRow::AccountPolicyState(address, Some(policy_state)) => {
                            self.account_policy_states.insert(address, policy_state);
                        }
                        StateRow::Watcher(address, _) if absent => {
                            self.watchers.remove(&address);
                        }
                        StateRow::Watcher(address, watcher) => {
                            self.watchers.insert(address, watcher);
                        }
                        StateRow::DelayedTransfer(key, None) => {
                            self.delayed_transfers.remove(&key);
                        }
                        StateRow::DelayedTransfer(key, Some(delayed_transfer)) => {
                            self.delayed_transfers.insert(key, delayed_transfer);
                        }
                        // The absent value is 0, where the counter starts.
                        StateRow::DelayedSequence(next_sequence_number) => {
                            self.next_delayed_sequence_number = next_sequence_number;
                        }
                    }
                }
                WriteOp::PutBlockUndo { block_hash, undo } => {
                    self.block_undo.insert(block_hash, undo);
                }
                WriteOp::DeleteBlockUndo { block_hash } => {
                    self.block_undo.remove(&block_hash);
                }
                WriteOp::PutBlockReleases {
                    block_hash,
                    releases,
                } => {
                    self.block_releases.insert(block_hash, releases);
                }
                WriteOp::DeleteBlockReleases { block_hash } => {
                    self.block_releases.remove(&block_hash);
                }
                WriteOp::PutTransferStatus {
                    tx_hash,
                    block_hash,
                    entry,
                } => {
                    self.transfer_status.insert((tx_hash, block_hash), entry);
                }
                WriteOp::DeleteTransferStatus {
                    tx_hash,
                    block_hash,
                } => {
                    self.transfer_status.remove(&(tx_hash, block_hash));
                }
                WriteOp::PutFinalityState(state) => self.finality_state = Some(state),
                WriteOp::PutScore { ip, score } => {
                    self.peer_scores.insert(ip, score);
                }
                WriteOp::DeleteScore { ip } => {
                    self.peer_scores.remove(&ip);
                }
                WriteOp::PutProvenRange { range } => {
                    self.proven_ranges.insert(range.after, range);
                }
                WriteOp::DeleteProvenRange { after } => {
                    self.proven_ranges.remove(&after);
                }
                WriteOp::PutChainProof { chain_proof } => {
                    self.chain_proof = Some(chain_proof);
                }
                WriteOp::DeleteChainProof => {
                    self.chain_proof = None;
                }
                WriteOp::PruneBlock {
                    block_hash,
                    undo,
                    list,
                } => {
                    if undo {
                        self.block_undo.remove(&block_hash);
                    }
                    if list {
                        self.block_txs.remove(&block_hash);
                    }
                }
                WriteOp::PruneTxs {
                    block_hash,
                    first_position,
                    listed,
                    entries,
                    bodies,
                } => {
                    for (position, tx_hash) in (first_position..).zip(listed) {
                        if let Some(blocks) = self.tx_blocks.get_mut(&tx_hash) {
                            blocks.remove(&(block_hash, position));
                            if blocks.is_empty() {
                                self.tx_blocks.remove(&tx_hash);
                            }
                        }
                    }
                    for entry in entries {
                        self.txs.remove(&entry.storage_key());
                    }
                    for tx_hash in bodies {
                        self.tx_bodies.remove(&tx_hash);
                    }
                }
                WriteOp::SetPruneFloors { floors } => {
                    self.prune_floors = floors;
                }
                WriteOp::SetPruneLeftover { leftover } => {
                    self.prune_leftover = leftover;
                }
            }
        }
    }

    fn tx(&self, tx_hash: TxHash) -> Option<Transaction> {
        self.txs
            .range(TxListEntry::storage_keys(tx_hash))
            .find_map(|(_, authorization)| self.signed_copy(tx_hash, authorization))
    }

    fn listed_tx(&self, entry: &TxListEntry) -> Option<Transaction> {
        self.signed_copy(entry.tx_hash, self.txs.get(&entry.storage_key())?)
    }

    fn tx_body(&self, tx_hash: TxHash) -> Option<TxBody> {
        self.tx_bodies.get(&tx_hash).cloned()
    }

    fn has_tx(&self, tx_hash: TxHash) -> bool {
        self.tx_bodies.contains_key(&tx_hash)
    }

    fn has_entry(&self, entry: &TxListEntry) -> bool {
        self.txs.contains_key(&entry.storage_key())
    }

    fn proven_by(&self, entry: &TxListEntry) -> Option<BlockHash> {
        match self.txs.get(&entry.storage_key())? {
            StoredAuthorization::Signed(_) => None,
            StoredAuthorization::Proven(after) => Some(*after),
        }
    }

    fn header(&self, block_hash: BlockHash) -> Option<StoredHeader> {
        self.headers.get(&block_hash).copied()
    }

    fn aux_pow(&self, block_hash: BlockHash) -> Option<AuxPow> {
        self.aux_pows.get(&block_hash).cloned()
    }

    fn headers(&self) -> Vec<(BlockHash, StoredHeader)> {
        self.headers
            .iter()
            .map(|(hash, stored)| (*hash, *stored))
            .collect()
    }

    fn block_txs(&self, block_hash: BlockHash) -> Option<Vec<TxListEntry>> {
        self.block_txs.get(&block_hash).cloned()
    }

    fn blocks_including(&self, tx_hash: TxHash) -> Vec<(BlockHash, u32)> {
        self.tx_blocks
            .get(&tx_hash)
            .map(|blocks| blocks.iter().copied().collect())
            .unwrap_or_default()
    }

    fn main_chain(&self) -> impl Iterator<Item = (Height, BlockHash)> {
        self.main_chain
            .iter()
            .map(|(&height, &hash)| (height, hash))
    }

    fn main_chain_at(&self, height: Height) -> Option<BlockHash> {
        self.main_chain.get(&height).copied()
    }

    fn head(&self) -> Option<ChainHead> {
        self.head
    }

    fn block_undo(&self, block_hash: BlockHash) -> Option<BlockUndo> {
        self.block_undo.get(&block_hash).cloned()
    }

    fn block_releases(&self, block_hash: BlockHash) -> Option<Vec<ReleaseListEntry>> {
        self.block_releases.get(&block_hash).cloned()
    }

    fn transfer_status(&self, tx_hash: TxHash) -> Vec<(BlockHash, TransferStatusEntry)> {
        self.transfer_status
            .range((tx_hash, BlockHash::from([0; 32]))..=(tx_hash, BlockHash::from([0xff; 32])))
            .map(|(&(_, block_hash), &entry)| (block_hash, entry))
            .collect()
    }

    fn peer_scores(&self) -> Vec<(IpAddr, u8)> {
        self.peer_scores
            .iter()
            .map(|(ip, score)| (*ip, *score))
            .collect()
    }

    fn finality_state(&self) -> Option<FinalityState> {
        self.finality_state.clone()
    }

    fn proven_range(&self, after: BlockHash) -> Option<ProvenRange> {
        self.proven_ranges.get(&after).copied()
    }

    fn chain_proof(&self) -> Option<ChainProof> {
        self.chain_proof.clone()
    }

    fn prune_floors(&self) -> PruneFloors {
        self.prune_floors
    }

    fn prune_leftover(&self) -> Option<PruneLeftover> {
        self.prune_leftover.clone()
    }
}

#[cfg(test)]
#[path = "storage_test.rs"]
mod storage_test;
